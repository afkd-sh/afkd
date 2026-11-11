//! The daemon's side of a machine joined to an organization: the [`Machine`] keeps the
//! [`link`] to the server open and runs the configuration the server assigns it,
//! held in memory only. Each assignment is the whole truth, so applying one is a decision
//! between it, the last one and what runs, made by [`plan`].

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use afkd_engine::clock::Clock;
use afkd_wire::cloud::{Assignment, CloudStatus, LinkState, Membership};
use afkd_wire::status::now_ms;

use self::link::{Link, LinkEvent};
use self::transport::Connect;

pub(crate) mod link;
pub(crate) mod transport;

/// Where a reload reads its config.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ConfigSource<'a> {
    /// The machine's own files, the entry file at the path.
    Files(&'a Path),
    /// A configuration, sent by the server and held in memory.
    Cloud {
        /// The configuration's name.
        name: &'a str,
        /// The server it came from.
        server: &'a str,
        /// Its files, keyed by their path from the config root.
        files: &'a BTreeMap<String, String>,
    },
    /// No config: a joined machine in no configuration, which runs nothing.
    Nothing(&'a Membership),
}

/// What an applied reload changed, for a machine to arm and stop what no operator will.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Applied {
    /// The new config's services.
    pub services: Vec<String>,
    /// The new config's services that arm at start.
    pub autostart: Vec<String>,
    /// The services the reload added, inserted parked.
    pub added: Vec<String>,
    /// The services the reload removed while they ran, left running.
    pub orphaned: Vec<String>,
    /// The running services whose config changed, staged for their next start.
    pub stale: Vec<String>,
}

/// The daemon a [`Machine`] drives: its reload, its running set and its control channel.
pub(crate) trait Daemon {
    /// Reloads from `source`, as a local reload does: `None` when nothing was applied, the
    /// last good config kept.
    fn reload(&mut self, source: ConfigSource<'_>) -> Option<Applied>;
    /// The services armed now, `instances auto` copies under their own names.
    fn live(&self) -> HashSet<String>;
    /// Arms `service`.
    fn start(&self, service: &str);
    /// Stops `service` and its copies gracefully: each run finishes first.
    fn stop(&self, service: &str);
    /// Stops `service` gracefully and arms it again on the config staged for it.
    fn restart(&self, service: &str);
    /// Forgets the stopped `service`, a drained configuration's, so nothing of it is left.
    fn forget(&self, service: &str);
    /// Writes one line about the link to stderr and the daemon log.
    fn note(&self, line: &str);
    /// Sets the machine's run limit to `limit` runs at once, `None` to clear it.
    fn set_limit(&self, limit: Option<u32>);
}

/// What to do with an assignment.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Apply {
    /// It runs what runs already.
    Nothing,
    /// The same configuration with other files: reload it.
    Edit,
    /// Another configuration, or none, and none of the applied services is live: apply it.
    Switch,
    /// Another configuration, or none, while these applied services are live: stop them, run
    /// nothing until they have settled, then apply it.
    Drain {
        /// The live services to stop.
        stop: Vec<String>,
    },
}

/// Decides how to apply `frame`, given the last frame `held`, the configuration whose config runs,
/// its services and the services `live` now. A frame that changes only the limit changes no
/// config.
pub(crate) fn plan(
    held: Option<&Assignment>,
    applied_configuration: Option<&str>,
    applied_services: &[String],
    live: &HashSet<String>,
    frame: &Assignment,
) -> Apply {
    let same_config =
        |held: &Assignment| held.configuration == frame.configuration && held.files == frame.files;
    if held.is_some_and(same_config) {
        return Apply::Nothing;
    }
    if frame.configuration.as_deref() == applied_configuration {
        return match applied_configuration {
            Some(_) => Apply::Edit,
            None => Apply::Nothing,
        };
    }
    let stop: Vec<String> = applied_services
        .iter()
        .filter(|service| live.iter().any(|name| of_family(name, service)))
        .cloned()
        .collect();
    if stop.is_empty() {
        Apply::Switch
    } else {
        Apply::Drain { stop }
    }
}

/// Whether the live `name` is `service` or one of its `instances auto` copies, `service.2`.
fn of_family(name: &str, service: &str) -> bool {
    name.strip_prefix(service)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// An assignment waiting for the services of the configuration it replaces to settle.
#[derive(Debug)]
struct Pending {
    frame: Assignment,
    draining: Vec<String>,
}

/// A joined daemon's cloud side: its membership, the link and where it stands, the last
/// assignment the server sent, the run limit it set, the configuration whose config runs and
/// an assignment waiting on a drain.
#[derive(Debug)]
pub(crate) struct Machine {
    membership: Membership,
    generation: u64,
    link: Option<Link>,
    state: LinkState,
    /// Why the link waits, while it does.
    reason: Option<String>,
    /// When the link came to `state` (epoch ms).
    since_ms: u64,
    held: Option<Assignment>,
    limit: Option<u32>,
    applied_configuration: Option<String>,
    applied_services: Vec<String>,
    pending: Option<Pending>,
}

impl Machine {
    /// A machine of `membership` whose link, of `generation`, opens through `connect` and
    /// tells `events` what it hears. It runs nothing until the server sends its configuration.
    /// With no `connect`, its TLS could not be set up, and it waits with nothing to wait for.
    pub(crate) fn start(
        membership: Membership,
        generation: u64,
        connect: Option<Arc<dyn Connect>>,
        clock: Arc<dyn Clock + Send + Sync>,
        events: impl Fn(u64, LinkEvent) + Send + 'static,
    ) -> Self {
        let link =
            connect.map(|connect| Link::start(&membership, generation, connect, clock, events));
        let (state, reason) = match link {
            Some(_) => (LinkState::Connecting, None),
            None => (
                LinkState::Waiting,
                Some("the link's TLS could not be set up".to_owned()),
            ),
        };
        Self {
            membership,
            generation,
            link,
            state,
            reason,
            since_ms: now_ms(),
            held: None,
            limit: None,
            applied_configuration: None,
            applied_services: Vec::new(),
            pending: None,
        }
    }

    /// The membership the machine links with.
    pub(crate) fn membership(&self) -> &Membership {
        &self.membership
    }

    /// What `status.json`'s `cloud` block says of the machine: its link, the configuration it
    /// runs and its run limit.
    pub(crate) fn status(&self) -> CloudStatus {
        CloudStatus {
            server: self.membership.server.clone(),
            link: self.state,
            configuration: self.applied_configuration.clone(),
            limit: self.limit,
            reason: self.reason.clone(),
            since_ms: self.since_ms,
        }
    }

    /// Whether an assignment waits for a drain, so the daemon looks again soon.
    pub(crate) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Takes what the link of `generation` heard. An event of a link already replaced is
    /// dropped: it may still arrive from a thread left to finish an open.
    pub(crate) fn on_event(&mut self, generation: u64, event: LinkEvent, daemon: &mut dyn Daemon) {
        if generation != self.generation {
            return;
        }
        let server = &self.membership.server;
        match event {
            LinkEvent::Connected => {
                daemon.note(&format!("cloud: linked to {server}"));
                self.link_to(LinkState::Connected, None);
            }
            LinkEvent::Lost(why) => {
                daemon.note(&format!("cloud: no link to {server} ({why}); trying again"));
                self.link_to(LinkState::Waiting, Some(why));
            }
            LinkEvent::Refused => {
                daemon.note(&format!(
                    "cloud: {server} refused this machine's credential; it runs nothing"
                ));
                self.link_to(LinkState::Refused, None);
                self.take(no_configuration(), false, daemon);
            }
            LinkEvent::Assignment(frame) => self.take(frame, false, daemon),
        }
    }

    /// Applies the last assignment again, as a local reload re-reads its files.
    pub(crate) fn reapply(&mut self, daemon: &mut dyn Daemon) {
        let frame = self.held.clone().unwrap_or_else(no_configuration);
        self.take(frame, true, daemon);
    }

    /// Forgets the drained services once none of them is live, then applies the assignment
    /// that waited for them, unless it is no configuration, which the drain applied already.
    pub(crate) fn settle(&mut self, daemon: &mut dyn Daemon) {
        let Some(pending) = &self.pending else {
            return;
        };
        let live = daemon.live();
        let settled = pending
            .draining
            .iter()
            .all(|service| !live.iter().any(|name| of_family(name, service)));
        if !settled {
            return;
        }
        if let Some(pending) = self.pending.take() {
            for service in &pending.draining {
                daemon.forget(service);
            }
            if pending.frame.configuration.is_some() {
                self.apply(&pending.frame, &Apply::Switch, daemon);
            }
        }
    }

    /// Leaves the organization: stops the link, clears the run limit and stops the
    /// configuration's live services, each run finishing first.
    pub(crate) fn leave(self, daemon: &dyn Daemon) {
        if let Some(link) = self.link {
            link.stop();
        }
        daemon.set_limit(None);
        let live = daemon.live();
        for service in &self.applied_services {
            if live.iter().any(|name| of_family(name, service)) {
                daemon.stop(service);
            }
        }
    }

    /// Takes `frame` as the server's word: sets its run limit, and applies its config now, or
    /// once a drain settles. `again` applies it even when it matches the last one. During a
    /// drain the frame only replaces the one waiting.
    fn take(&mut self, frame: Assignment, again: bool, daemon: &mut dyn Daemon) {
        // The limit is the machine's, not the configuration's, so it holds at once, a drain
        // or not. The server sends 1 to 64; a 0 would pause every run with nothing to say why.
        self.limit_to(frame.limit.max(1), daemon);
        // A frame during a drain waits for it too: the drained services are still live, and the
        // config applied meanwhile is the empty one, so a decision now would re-adopt them.
        if let Some(pending) = &mut self.pending {
            pending.frame.clone_from(&frame);
            self.held = Some(frame);
            return;
        }
        let held = if again { None } else { self.held.as_ref() };
        let decision = plan(
            held,
            self.applied_configuration.as_deref(),
            &self.applied_services,
            &daemon.live(),
            &frame,
        );
        self.held = Some(frame.clone());
        match decision {
            // A reapply reloads what runs, as a local reload re-reads unchanged files.
            Apply::Nothing if again => self.apply(&frame, &Apply::Edit, daemon),
            Apply::Nothing => {}
            Apply::Drain { stop } => {
                for service in &stop {
                    daemon.stop(service);
                }
                self.apply(&no_configuration(), &Apply::Switch, daemon);
                self.pending = Some(Pending {
                    frame,
                    draining: stop,
                });
            }
            apply => self.apply(&frame, &apply, daemon),
        }
    }

    /// Moves the link to `state` for `reason`, stamping the time only when the state changes,
    /// so a link that keeps failing reads as waiting since its first failure.
    fn link_to(&mut self, state: LinkState, reason: Option<String>) {
        if self.state != state {
            self.state = state;
            self.since_ms = now_ms();
        }
        self.reason = reason;
    }

    /// Sets the run limit to `limit`, when it is not that already.
    fn limit_to(&mut self, limit: u32, daemon: &dyn Daemon) {
        if self.limit != Some(limit) {
            daemon.set_limit(Some(limit));
            self.limit = Some(limit);
        }
    }

    /// Reloads `frame`'s config and does what no operator will: arms the added services that
    /// `autostart` on an edit and every one on a switch, restarts each running service whose
    /// config an edit changed, its run finishing first, and stops the services an edit removed.
    fn apply(&mut self, frame: &Assignment, apply: &Apply, daemon: &mut dyn Daemon) {
        let source = match &frame.configuration {
            Some(name) => ConfigSource::Cloud {
                name,
                server: &self.membership.server,
                files: &frame.files,
            },
            None => ConfigSource::Nothing(&self.membership),
        };
        let Some(applied) = daemon.reload(source) else {
            return;
        };
        let arm: Vec<&String> = match apply {
            Apply::Edit => applied
                .added
                .iter()
                .filter(|name| applied.autostart.contains(name))
                .collect(),
            _ => applied.autostart.iter().collect(),
        };
        for service in arm {
            daemon.start(service);
        }
        if *apply == Apply::Edit {
            for service in &applied.stale {
                daemon.restart(service);
            }
            for service in &applied.orphaned {
                daemon.stop(service);
            }
        }
        self.applied_configuration.clone_from(&frame.configuration);
        self.applied_services = applied.services;
    }
}

/// The assignment of a machine in no configuration.
fn no_configuration() -> Assignment {
    Assignment {
        configuration: None,
        limit: 1,
        files: BTreeMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use afkd_engine::testutil::FakeClock;

    use super::transport::{OpenFault, Session};
    use super::*;

    fn frame(configuration: Option<&str>, daemon: &str) -> Assignment {
        Assignment {
            configuration: configuration.map(str::to_owned),
            limit: 1,
            files: BTreeMap::from([("daemon.afkd".to_owned(), daemon.to_owned())]),
        }
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn live(names: &[&str]) -> HashSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn plan_reads_each_assignment_against_the_last_and_what_runs() {
        let develop = frame(Some("develop"), "// 監視 one\n");
        let services = names(&["ticker", "builder"]);

        // The same config, again or with only its limit changed, runs what runs.
        let raised = Assignment {
            limit: 3,
            ..develop.clone()
        };
        for again in [&develop, &raised] {
            assert_eq!(
                plan(
                    Some(&develop),
                    Some("develop"),
                    &services,
                    &live(&[]),
                    again
                ),
                Apply::Nothing
            );
        }
        // No configuration after no configuration runs nothing either.
        let none = no_configuration();
        assert_eq!(plan(None, None, &[], &live(&[]), &none), Apply::Nothing);

        // The same configuration with other files is an edit.
        let edited = frame(Some("develop"), "// 監視 two\n");
        assert_eq!(
            plan(
                Some(&develop),
                Some("develop"),
                &services,
                &live(&["ticker"]),
                &edited
            ),
            Apply::Edit
        );

        // A first configuration, or another while nothing of the old one is live, switches.
        assert_eq!(plan(None, None, &[], &live(&[]), &develop), Apply::Switch);
        let nightly = frame(Some("nightly"), "// 夜\n");
        assert_eq!(
            plan(
                Some(&develop),
                Some("develop"),
                &services,
                &live(&["other"]),
                &nightly
            ),
            Apply::Switch
        );

        // Another configuration or none while the old one's services or copies are live drains
        // them.
        for next in [&nightly, &none] {
            assert_eq!(
                plan(
                    Some(&develop),
                    Some("develop"),
                    &services,
                    &live(&["builder.2", "builderx", "other"]),
                    next
                ),
                Apply::Drain {
                    stop: names(&["builder"])
                }
            );
        }
    }

    /// A [`Daemon`] that records what the machine asks of it.
    #[derive(Default)]
    struct Recorder {
        live: HashSet<String>,
        /// What the next reload applies; `None` refuses it.
        applies: Option<Applied>,
        calls: Mutex<Vec<String>>,
    }

    impl Recorder {
        fn calls(&self) -> Vec<String> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }
    }

    impl Daemon for Recorder {
        fn reload(&mut self, source: ConfigSource<'_>) -> Option<Applied> {
            let call = match source {
                ConfigSource::Files(path) => format!("reload files {}", path.display()),
                ConfigSource::Cloud { name, files, .. } => {
                    format!("reload configuration {name} {:?}", files.get("daemon.afkd"))
                }
                ConfigSource::Nothing(_) => "reload nothing".to_owned(),
            };
            self.calls.lock().unwrap().push(call);
            match source {
                ConfigSource::Nothing(_) => Some(Applied::default()),
                _ => self.applies.clone(),
            }
        }

        fn live(&self) -> HashSet<String> {
            self.live.clone()
        }

        fn start(&self, service: &str) {
            self.calls.lock().unwrap().push(format!("start {service}"));
        }

        fn stop(&self, service: &str) {
            self.calls.lock().unwrap().push(format!("stop {service}"));
        }

        fn restart(&self, service: &str) {
            self.calls
                .lock()
                .unwrap()
                .push(format!("restart {service}"));
        }

        fn forget(&self, service: &str) {
            self.calls.lock().unwrap().push(format!("forget {service}"));
        }

        fn note(&self, _: &str) {}

        fn set_limit(&self, limit: Option<u32>) {
            let call = match limit {
                Some(limit) => format!("limit {limit}"),
                None => "limit none".to_owned(),
            };
            self.calls.lock().unwrap().push(call);
        }
    }

    fn machine() -> Machine {
        Machine::start(
            Membership {
                server: "https://app.afkd.sh".to_owned(),
                organization: "acme".to_owned(),
                machine: "orbit-日本".to_owned(),
                credential: "afk_machine_test".to_owned(),
            },
            3,
            None,
            Arc::new(FakeClock::new([])),
            |_, _| {},
        )
    }

    #[test]
    fn an_event_of_a_replaced_link_is_dropped_and_one_of_the_current_link_applied() {
        let mut daemon = Recorder {
            applies: Some(Applied {
                services: names(&["ticker", "manual"]),
                autostart: names(&["ticker"]),
                added: names(&["ticker", "manual"]),
                ..Applied::default()
            }),
            ..Recorder::default()
        };
        let mut machine = machine();
        let develop = frame(Some("develop"), "// 監視\n");
        machine.on_event(2, LinkEvent::Assignment(develop.clone()), &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new(), "generation 2 is gone");
        machine.on_event(3, LinkEvent::Assignment(develop), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "limit 1",
                "reload configuration develop Some(\"// 監視\\n\")",
                "start ticker"
            ]
        );
    }

    #[test]
    fn an_edit_arms_the_added_autostart_services_and_stops_the_removed_ones() {
        let mut daemon = Recorder {
            applies: Some(Applied {
                services: names(&["ticker", "builder"]),
                autostart: names(&["ticker", "builder"]),
                added: names(&["ticker", "builder"]),
                ..Applied::default()
            }),
            ..Recorder::default()
        };
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(Some("develop"), "a")),
            &mut daemon,
        );
        daemon.calls();
        daemon.live = live(&["ticker", "builder"]);
        daemon.applies = Some(Applied {
            services: names(&["ticker", "nightly", "parked"]),
            autostart: names(&["ticker", "nightly"]),
            added: names(&["nightly", "parked"]),
            orphaned: names(&["builder"]),
            stale: names(&["ticker"]),
        });
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(Some("develop"), "b")),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration develop Some(\"b\")",
                "start nightly",
                "restart ticker",
                "stop builder"
            ]
        );
        // A reload that applies nothing keeps the configuration, and a later identical frame is no
        // news.
        daemon.applies = None;
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(Some("develop"), "c")),
            &mut daemon,
        );
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(Some("develop"), "c")),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["reload configuration develop Some(\"c\")"]);
        assert_eq!(machine.applied_configuration.as_deref(), Some("develop"));
    }

    #[test]
    fn taking_the_machine_out_drains_its_services_and_another_configuration_waits_for_them() {
        let mut daemon = Recorder {
            applies: Some(Applied {
                services: names(&["builder"]),
                autostart: names(&["builder"]),
                added: names(&["builder"]),
                ..Applied::default()
            }),
            ..Recorder::default()
        };
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(Some("develop"), "a")),
            &mut daemon,
        );
        daemon.calls();

        // Another configuration while `builder` runs: stop it, run nothing, wait.
        daemon.live = live(&["builder"]);
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(Some("nightly"), "n")),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["stop builder", "reload nothing"]);
        assert!(machine.is_pending());
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new(), "builder still runs");

        // Once it settled the new configuration applies, every autostart service armed.
        daemon.live = live(&[]);
        machine.settle(&mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "forget builder",
                "reload configuration nightly Some(\"n\")",
                "start builder"
            ]
        );
        assert!(!machine.is_pending());

        // A refused credential is taken out of the configuration.
        daemon.live = live(&["builder"]);
        machine.on_event(3, LinkEvent::Refused, &mut daemon);
        assert_eq!(daemon.calls(), ["stop builder", "reload nothing"]);
        daemon.live = live(&[]);
        machine.settle(&mut daemon);
        assert_eq!(
            daemon.calls(),
            ["forget builder"],
            "no configuration is applied already"
        );
        assert_eq!(machine.applied_configuration, None);
    }

    /// A machine in `develop` running `builder`, then taken out of it while `builder` is live:
    /// the drain is pending.
    fn draining_builder() -> (Machine, Recorder) {
        let mut daemon = Recorder {
            applies: Some(Applied {
                services: names(&["builder"]),
                autostart: names(&["builder"]),
                added: names(&["builder"]),
                ..Applied::default()
            }),
            ..Recorder::default()
        };
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(Some("develop"), "a")),
            &mut daemon,
        );
        daemon.live = live(&["builder"]);
        machine.on_event(3, LinkEvent::Assignment(no_configuration()), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "limit 1",
                "reload configuration develop Some(\"a\")",
                "start builder",
                "stop builder",
                "reload nothing"
            ]
        );
        assert!(machine.is_pending());
        (machine, daemon)
    }

    #[test]
    fn the_same_frame_again_during_a_drain_keeps_the_drain() {
        let (mut machine, mut daemon) = draining_builder();
        // A reconnect re-sends the assignment, and a refused credential retries no configuration.
        machine.on_event(3, LinkEvent::Assignment(no_configuration()), &mut daemon);
        machine.on_event(3, LinkEvent::Refused, &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());
        assert!(machine.is_pending());
        daemon.live = live(&[]);
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), ["forget builder"]);
        assert!(!machine.is_pending());
    }

    #[test]
    fn a_configuration_put_back_during_a_drain_waits_for_its_services_to_settle() {
        let (mut machine, mut daemon) = draining_builder();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(Some("develop"), "a")),
            &mut daemon,
        );
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new(), "builder still runs");
        daemon.live = live(&[]);
        machine.settle(&mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "forget builder",
                "reload configuration develop Some(\"a\")",
                "start builder"
            ]
        );
        assert_eq!(machine.applied_configuration.as_deref(), Some("develop"));
    }

    #[test]
    fn a_reapply_during_a_drain_applies_nothing_early() {
        let (mut machine, mut daemon) = draining_builder();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(Some("nightly"), "n")),
            &mut daemon,
        );
        machine.reapply(&mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new(), "builder still runs");
        daemon.live = live(&[]);
        machine.settle(&mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "forget builder",
                "reload configuration nightly Some(\"n\")",
                "start builder"
            ]
        );
    }

    #[test]
    fn a_reapply_reloads_the_held_configuration_even_unchanged() {
        let mut daemon = Recorder {
            applies: Some(Applied {
                services: names(&["ticker"]),
                autostart: names(&["ticker"]),
                ..Applied::default()
            }),
            ..Recorder::default()
        };
        let mut machine = machine();
        machine.reapply(&mut daemon);
        assert_eq!(
            daemon.calls(),
            ["limit 1", "reload nothing"],
            "no configuration yet"
        );
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(Some("develop"), "a")),
            &mut daemon,
        );
        daemon.calls();
        machine.reapply(&mut daemon);
        assert_eq!(daemon.calls(), ["reload configuration develop Some(\"a\")"]);
    }

    /// A recorder whose reloads apply `ticker`, armed at start.
    fn ticking() -> Recorder {
        Recorder {
            applies: Some(Applied {
                services: names(&["ticker"]),
                autostart: names(&["ticker"]),
                added: names(&["ticker"]),
                ..Applied::default()
            }),
            ..Recorder::default()
        }
    }

    /// `frame` with the run limit `limit`.
    fn limited(frame: Assignment, limit: u32) -> Assignment {
        Assignment { limit, ..frame }
    }

    #[test]
    fn a_frame_sets_the_limit_before_its_config_reloads() {
        let mut daemon = ticking();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(limited(frame(Some("develop"), "// 監視\n"), 2)),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls(),
            [
                "limit 2",
                "reload configuration develop Some(\"// 監視\\n\")",
                "start ticker"
            ]
        );
    }

    #[test]
    fn a_frame_that_changes_only_the_limit_retunes_it_and_reloads_nothing() {
        let mut daemon = ticking();
        let mut machine = machine();
        let develop = frame(Some("develop"), "// 監視\n");
        machine.on_event(3, LinkEvent::Assignment(develop.clone()), &mut daemon);
        daemon.calls();
        daemon.live = live(&["ticker"]);
        machine.on_event(
            3,
            LinkEvent::Assignment(limited(develop.clone(), 3)),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["limit 3"]);
        // The same limit again is no news, and a limit of 0 is taken as 1.
        machine.on_event(
            3,
            LinkEvent::Assignment(limited(develop.clone(), 3)),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), Vec::<String>::new());
        machine.on_event(3, LinkEvent::Assignment(limited(develop, 0)), &mut daemon);
        assert_eq!(daemon.calls(), ["limit 1"]);
    }

    #[test]
    fn a_limit_during_a_drain_applies_at_once() {
        let (mut machine, mut daemon) = draining_builder();
        machine.on_event(
            3,
            LinkEvent::Assignment(limited(frame(Some("nightly"), "n"), 2)),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["limit 2"]);
        assert!(machine.is_pending(), "the limit ended the drain");
    }

    #[test]
    fn leaving_clears_the_limit() {
        let mut daemon = ticking();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(limited(frame(Some("develop"), "a"), 4)),
            &mut daemon,
        );
        daemon.calls();
        daemon.live = live(&["ticker"]);
        machine.leave(&daemon);
        assert_eq!(daemon.calls(), ["limit none", "stop ticker"]);
    }

    /// A server no open reaches.
    struct NoServer;

    impl Connect for NoServer {
        fn open(&self, _: &str, _: &str) -> Result<Box<dyn Session>, OpenFault> {
            Err(OpenFault::Unreachable(
                "Connection refused (os error 111)".to_owned(),
            ))
        }
    }

    #[test]
    fn the_status_follows_the_link() {
        // A link that could not be set up waits from the start, and says why.
        let unset = machine().status();
        assert_eq!(unset.link, LinkState::Waiting);
        assert_eq!(
            unset.reason.as_deref(),
            Some("the link's TLS could not be set up")
        );

        let mut daemon = ticking();
        let mut machine = Machine::start(
            machine().membership,
            3,
            Some(Arc::new(NoServer)),
            Arc::new(FakeClock::new([])),
            |_, _| {},
        );
        assert_eq!(
            machine.status(),
            CloudStatus {
                server: "https://app.afkd.sh".to_owned(),
                link: LinkState::Connecting,
                configuration: None,
                limit: None,
                reason: None,
                since_ms: machine.since_ms,
            }
        );

        // A second failure keeps the time the link began to wait, and says the newer reason.
        machine.on_event(
            3,
            LinkEvent::Lost("Connection refused (os error 111)".to_owned()),
            &mut daemon,
        );
        assert_eq!(machine.status().link, LinkState::Waiting);
        machine.since_ms = 1;
        machine.on_event(
            3,
            LinkEvent::Lost("the server closed the link: 媒体 restarting".to_owned()),
            &mut daemon,
        );
        let waiting = machine.status();
        assert_eq!(
            waiting.reason.as_deref(),
            Some("the server closed the link: 媒体 restarting")
        );
        assert_eq!(waiting.since_ms, 1);

        // Linked, the reason goes; the frame gives the configuration and the limit.
        machine.on_event(3, LinkEvent::Connected, &mut daemon);
        machine.on_event(
            3,
            LinkEvent::Assignment(limited(frame(Some("媒体 builds"), "// 監視\n"), 2)),
            &mut daemon,
        );
        let linked = machine.status();
        assert_eq!(
            (linked.link, linked.reason.as_deref(), linked.since_ms > 1),
            (LinkState::Connected, None, true)
        );
        assert_eq!(
            (linked.configuration.as_deref(), linked.limit),
            (Some("媒体 builds"), Some(2))
        );

        // An event of a replaced link changes nothing.
        machine.on_event(2, LinkEvent::Refused, &mut daemon);
        assert_eq!(machine.status(), linked);

        daemon.live = live(&["ticker"]);
        machine.on_event(3, LinkEvent::Refused, &mut daemon);
        let refused = machine.status();
        assert_eq!((refused.link, refused.reason), (LinkState::Refused, None));
    }
}

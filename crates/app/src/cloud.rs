//! The daemon's side of a machine joined to an organization: the [`Machine`] keeps the
//! [`link`] to the server open and runs the configurations the server assigns it, side by side
//! and held in memory only. Each assignment is the whole truth, so applying one is a decision
//! between it, the last one and what runs, made by [`plan`]. A configuration that imports a
//! plugin the machine lacks installs it first, while the configs before it keep running. Why a
//! configuration's config does not run goes back over the link, for the machine's row. An
//! organization not paid for runs nothing: its machine drains, then removes the plugins it
//! installed for the configurations.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::sync::Arc;

use afkd_engine::clock::Clock;
use afkd_wire::cloud::{Assignment, CloudInstall, CloudStatus, LinkState, Membership};
use afkd_wire::status::now_ms;

use crate::configurations::ConfigurationFault;

use self::link::{Link, LinkEvent};
use self::transport::Connect;

pub(crate) mod link;
pub(crate) mod transport;

/// Where a reload reads its config.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ConfigSource<'a> {
    /// The machine's own files, the entry file at the path.
    Files(&'a Path),
    /// The configurations sent by the server and held in memory, each loaded apart.
    Cloud {
        /// The server they came from.
        server: &'a str,
        /// Each configuration's files by its name, keyed by their path from its root.
        configurations: &'a BTreeMap<String, BTreeMap<String, String>>,
        /// The configurations that do not run whatever their files say, and why: each keeps
        /// its last good config, if it has one.
        refused: &'a BTreeMap<String, String>,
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
    /// Each configuration that does not run as it was sent, and why.
    pub faults: BTreeMap<String, ConfigurationFault>,
}

/// How one plugin a configuration imports fared when the machine installed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InstallOutcome {
    /// It was placed, at the version its manifest declares.
    Placed(String),
    /// It was installed already when the install looked, by another hand.
    Present,
    /// It is not installed, and why.
    Failed(String),
}

/// One plugin a machine installed for a configuration, and how it fared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Installed {
    /// The plugin, `@scope/leaf`, as the configuration imports it.
    pub plugin: String,
    /// How its install fared.
    pub outcome: InstallOutcome,
}

/// The daemon a [`Machine`] drives: its reload, its plugins, its running set and its control
/// channel.
pub(crate) trait Daemon {
    /// Reloads from `source`, as a local reload does: what it applied, or why nothing was, the
    /// last good config kept.
    fn reload(&mut self, source: ConfigSource<'_>) -> Result<Applied, String>;
    /// The plugins a configuration's `files` import that are not installed, sorted, each once.
    fn missing_plugins(&self, files: &BTreeMap<String, String>) -> Vec<String>;
    /// Installs `plugins` off the caller's thread, as `afkd install <name>` does each, marking
    /// each one it places as installed for `organization`'s configurations, and hands what each
    /// did to [`Machine::on_installed`] with `generation` and `ticket`.
    fn install(&self, generation: u64, ticket: u64, organization: &str, plugins: Vec<String>);
    /// The installed plugins a daemon joined to `organization` installed for its configurations,
    /// whichever process placed them, as their marks on disk say, in listing order.
    fn placed(&self, organization: &str) -> Vec<String>;
    /// Removes `plugin`, one installed for the organization's configurations, as `afkd uninstall
    /// <name>` does: why not, when the removal is refused.
    fn uninstall(&self, plugin: &str) -> Result<(), String>;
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
    /// The same configurations with other files: reload them.
    Edit,
    /// Other configurations, or none, and none of the applied services is live: apply them.
    Switch,
    /// Other configurations, or none, while these applied services are live: stop them, run
    /// nothing until they have settled, then apply them.
    Drain {
        /// The live services to stop.
        stop: Vec<String>,
    },
}

/// Decides how to apply `frame`, given the last frame `held`, the configurations of the frame last
/// applied, by name, their services and the services `live` now. A frame that changes only the
/// limit changes no config. The frame is applied whole: one of the same configurations is an
/// edit of them all, and one that adds or drops a configuration switches every one.
pub(crate) fn plan(
    held: Option<&Assignment>,
    applied_configurations: &[String],
    applied_services: &[String],
    live: &HashSet<String>,
    frame: &Assignment,
) -> Apply {
    if held.is_some_and(|held| held.configurations == frame.configurations) {
        return Apply::Nothing;
    }
    if frame.configurations.keys().eq(applied_configurations) {
        return if applied_configurations.is_empty() {
            Apply::Nothing
        } else {
            Apply::Edit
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

/// The install in flight, one at a time: its ticket, and the frame that waits for it. `waiting`
/// is `None` once nothing waits: the machine was sent other configurations, and the install
/// only records what it did.
#[derive(Debug)]
struct Install {
    ticket: u64,
    waiting: Option<Waiting>,
}

/// A frame that waits for an install: its configurations, by name, the ones among them that
/// import a plugin it installs, and those plugins.
#[derive(Debug)]
struct Waiting {
    configurations: Vec<String>,
    importing: Vec<String>,
    plugins: Vec<String>,
}

/// A joined daemon's cloud side: its membership, the link and where it stands, the last
/// assignment the server sent, the run limit it set, the configurations it applied and the ones
/// whose config runs, an assignment waiting on a drain, the plugins it tried to install and the
/// install in flight, why each configuration it was last sent that does not run does not, whether
/// the organization is paid for, and the plugins installed for the configurations it could not
/// remove.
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
    /// The configurations of the frame last applied, by name.
    applied_configurations: Vec<String>,
    /// Of those, the ones whose config runs, as sent or their last good one.
    running: Vec<String>,
    applied_services: Vec<String>,
    pending: Option<Pending>,
    /// Each plugin installed for this assignment, and why it is not installed when it is not:
    /// tried once, until the next save, move or reapply.
    attempted: BTreeMap<String, Option<String>>,
    install: Option<Install>,
    /// The last install ticket handed out.
    tickets: u64,
    /// Each configuration whose config does not run as sent, and the line that says why.
    faults: BTreeMap<String, String>,
    /// Whether the last frame said the organization is not paid for.
    unpaid: bool,
    /// The plugins installed for the configurations whose removal was refused since the
    /// organization last turned unpaid: not tried again until it is paid for and turns unpaid
    /// anew.
    kept: BTreeSet<String>,
}

impl Machine {
    /// A machine of `membership` whose link, of `generation`, opens through `connect` and
    /// tells `events` what it hears. It runs nothing until the server sends its configurations.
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
            applied_configurations: Vec::new(),
            running: Vec::new(),
            applied_services: Vec::new(),
            pending: None,
            attempted: BTreeMap::new(),
            install: None,
            tickets: 0,
            faults: BTreeMap::new(),
            unpaid: false,
            kept: BTreeSet::new(),
        }
    }

    /// The membership the machine links with.
    pub(crate) fn membership(&self) -> &Membership {
        &self.membership
    }

    /// What `status.json`'s `cloud` block says of the machine: its link, the configurations it
    /// runs, its run limit, why the configurations it was sent do not run, what it installs for
    /// them and whether the organization is paid for. Several configurations' names are joined
    /// by `, `.
    pub(crate) fn status(&self) -> CloudStatus {
        CloudStatus {
            server: self.membership.server.clone(),
            link: self.state,
            configuration: (!self.running.is_empty()).then(|| self.running.join(", ")),
            limit: self.limit,
            reason: self.reason.clone(),
            since_ms: self.since_ms,
            fault: self.fault_line(),
            installing: self
                .install
                .as_ref()
                .and_then(|install| install.waiting.as_ref())
                .map(|waiting| CloudInstall {
                    configuration: waiting.importing.join(", "),
                    plugins: waiting.plugins.clone(),
                }),
            unpaid: self.unpaid,
        }
    }

    /// Why the configurations the server last sent do not run, each one's line naming it,
    /// joined by `; `; `None` when they all run or are still being installed for.
    pub(crate) fn fault_line(&self) -> Option<String> {
        (!self.faults.is_empty()).then(|| {
            self.faults
                .values()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("; ")
        })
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
                // A refused credential says nothing of whether the organization is paid for.
                let frame = Assignment {
                    unpaid: self.unpaid,
                    ..no_configuration()
                };
                self.take(frame, false, daemon);
            }
            LinkEvent::Assignment(frame) => self.take(frame, false, daemon),
        }
    }

    /// Applies the last assignment again, as a local reload re-reads its files, and tries again
    /// each plugin that could not be installed.
    pub(crate) fn reapply(&mut self, daemon: &mut dyn Daemon) {
        self.attempted.clear();
        let frame = self.held.clone().unwrap_or_else(no_configuration);
        self.take(frame, true, daemon);
    }

    /// Takes what the install of `generation` and `ticket` did: records how each plugin fared,
    /// then applies the last assignment again if a configuration waited for it, or, once the
    /// organization is not paid for and nothing drains, removes the plugins installed for the
    /// configurations. An install of a link already replaced, or not the one in flight, is
    /// dropped.
    pub(crate) fn on_installed(
        &mut self,
        generation: u64,
        ticket: u64,
        results: Vec<Installed>,
        daemon: &mut dyn Daemon,
    ) {
        if generation != self.generation {
            return;
        }
        let Some(install) = self.install.take_if(|install| install.ticket == ticket) else {
            return;
        };
        for Installed { plugin, outcome } in results {
            let problem = match outcome {
                InstallOutcome::Placed(version) => {
                    daemon.note(&format!("cloud: installed {plugin} {version}"));
                    None
                }
                InstallOutcome::Present => {
                    daemon.note(&format!("cloud: {plugin} is installed already"));
                    None
                }
                InstallOutcome::Failed(problem) => {
                    daemon.note(&format!(
                        "cloud: {plugin} could not be installed: {problem}"
                    ));
                    Some(problem)
                }
            };
            self.attempted.insert(plugin, problem);
        }
        if install.waiting.is_some() {
            if let Some(held) = self.held.clone() {
                self.take(held, true, daemon);
            }
        }
        if self.unpaid && self.pending.is_none() {
            self.drop_placed(daemon);
        }
    }

    /// Forgets the drained services once none of them is live, then applies the assignment
    /// that waited for them, unless it is no configuration, which the drain applied already. Of
    /// an organization not paid for, it then removes the plugins installed for the configurations.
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
            if !pending.frame.configurations.is_empty() {
                self.apply(&pending.frame, &Apply::Switch, daemon);
            }
            if pending.frame.unpaid {
                self.drop_placed(daemon);
            }
        }
    }

    /// Leaves the organization: stops the link, clears the run limit and stops the
    /// configurations' live services, each run finishing first.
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

    /// Takes `frame` as the server's word: sets its run limit, and applies its config now, once
    /// a drain settles, or once the plugins it waits for are installed. `again` applies it even
    /// when it matches the last one. During a drain, or an install for its configurations, the
    /// frame only replaces the one waiting. A frame of an organization not paid for is one of no
    /// configuration, and once nothing of the configurations runs, the plugins installed for them
    /// go.
    fn take(&mut self, mut frame: Assignment, again: bool, daemon: &mut dyn Daemon) {
        // The limit is the machine's, not the configuration's, so it holds at once, a drain
        // or not. The server sends 1 to 64; a 0 would pause every run with nothing to say why.
        self.limit_to(frame.limit.max(1), daemon);
        // An organization not paid for runs nothing, whatever the frame's configurations hold.
        if frame.unpaid {
            frame.configurations.clear();
        }
        self.paid_to(frame.unpaid, daemon);
        // A save or a move tries each plugin again; the same frame, as a reconnect resends it,
        // does not.
        let changed = self
            .held
            .as_ref()
            .is_none_or(|held| held.configurations != frame.configurations);
        if changed {
            self.attempted.clear();
        }
        // A fault is the word on one configuration, moot once the server no longer sends it.
        if self
            .faults
            .keys()
            .any(|name| !frame.configurations.contains_key(name))
        {
            let mut faults = std::mem::take(&mut self.faults);
            faults.retain(|name, _| frame.configurations.contains_key(name));
            self.fault_to(faults);
        }
        // A frame during a drain waits for it too: the drained services are still live, and the
        // config applied meanwhile is the empty one, so a decision now would re-adopt them.
        if let Some(pending) = &mut self.pending {
            pending.frame.clone_from(&frame);
            self.held = Some(frame);
            return;
        }
        if let Some(install) = &mut self.install {
            if let Some(waiting) = &install.waiting {
                // The newest frame of the configurations being installed for is the one they
                // load once the install ends.
                if frame.configurations.keys().eq(&waiting.configurations) {
                    self.held = Some(frame);
                    return;
                }
                // Any other frame is applied now, so a revoked key or a move stops what runs
                // at once; the install only records what it did.
                let gone: Vec<&str> = waiting
                    .importing
                    .iter()
                    .filter(|name| !frame.configurations.contains_key(*name))
                    .map(String::as_str)
                    .collect();
                daemon.note(&match gone.as_slice() {
                    [] => format!(
                        "cloud: this machine's configurations changed; the plugin install for \
                         {} is not waited for",
                        waiting.importing.join(", ")
                    ),
                    [name] => format!(
                        "cloud: {name} is no longer this machine's configuration; its plugin \
                         install is not waited for"
                    ),
                    _ => format!(
                        "cloud: {} are no longer this machine's configurations; their plugin \
                         install is not waited for",
                        gone.join(", ")
                    ),
                });
                install.waiting = None;
            }
        }
        let held = if again { None } else { self.held.as_ref() };
        let decision = plan(
            held,
            &self.applied_configurations,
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
        // The plugins installed for the configurations go once nothing of them runs; a drain
        // removes them as it settles, so none goes from under a run in flight.
        if self.unpaid && self.pending.is_none() {
            self.drop_placed(daemon);
        }
    }

    /// Records whether the organization is paid for, as `unpaid` says, and says so when that
    /// changes. A change tries each plugin kept from removal again once the organization next
    /// turns unpaid.
    fn paid_to(&mut self, unpaid: bool, daemon: &dyn Daemon) {
        if self.unpaid == unpaid {
            return;
        }
        self.unpaid = unpaid;
        self.kept.clear();
        let organization = &self.membership.organization;
        daemon.note(&if unpaid {
            format!("cloud: {organization} is not paid for; this machine runs nothing until it is")
        } else {
            format!("cloud: {organization} is paid for again")
        });
    }

    /// Removes each plugin installed for the organization's configurations, whichever daemon
    /// process placed it, as `afkd uninstall` does, and says so. One whose removal is refused, as
    /// one the machine's own files import is, stays, said why, and is not tried again while the
    /// organization stays unpaid.
    fn drop_placed(&mut self, daemon: &dyn Daemon) {
        let organization = &self.membership.organization;
        for plugin in daemon.placed(organization) {
            if self.kept.contains(&plugin) {
                continue;
            }
            daemon.note(&match daemon.uninstall(&plugin) {
                Ok(()) => {
                    format!(
                        "cloud: removed {plugin}, installed for {organization}'s configurations"
                    )
                }
                Err(why) => {
                    let line = format!("cloud: {plugin} could not be removed: {why}");
                    self.kept.insert(plugin);
                    line
                }
            });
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

    /// Reloads `frame`'s configurations and does what no operator will: arms the added services
    /// that `autostart` on an edit and every one on a switch, restarts each running service whose
    /// config an edit changed, its run finishing first, and stops the services an edit removed.
    /// A configuration importing a plugin not installed first installs it, and the frame reloads
    /// nothing until the install ends; one whose plugin could not be installed, or that the
    /// reload refuses, keeps what it runs and says why, and the others run as sent.
    fn apply(&mut self, frame: &Assignment, apply: &Apply, daemon: &mut dyn Daemon) {
        let refused;
        let source = if frame.configurations.is_empty() {
            ConfigSource::Nothing(&self.membership)
        } else {
            let Some(missing) = self.plugin_refusals(frame, daemon) else {
                return;
            };
            // Not one configuration loads: nothing reloads, and each keeps what it runs.
            if missing.len() == frame.configurations.len() {
                let faults = missing
                    .iter()
                    .map(|(name, why)| {
                        let line = fault_of(name, why, self.running.contains(name));
                        (name.clone(), line)
                    })
                    .collect();
                self.fail(faults, daemon);
                return;
            }
            refused = missing;
            ConfigSource::Cloud {
                server: &self.membership.server,
                configurations: &frame.configurations,
                refused: &refused,
            }
        };
        let applied = match daemon.reload(source) {
            Ok(applied) => applied,
            Err(why) => {
                // Nothing of the frame applied: each configuration keeps what it runs.
                let faults = frame
                    .configurations
                    .keys()
                    .map(|name| {
                        let line = fault_of(name, &why, self.running.contains(name));
                        (name.clone(), line)
                    })
                    .collect();
                self.fail(faults, daemon);
                return;
            }
        };
        let faults = applied
            .faults
            .iter()
            .map(|(name, fault)| (name.clone(), fault_of(name, &fault.why, fault.kept)))
            .collect();
        self.fail(faults, daemon);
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
        self.applied_configurations = frame.configurations.keys().cloned().collect();
        // A configuration that runs neither its new config nor its last good one is not one this
        // machine runs.
        self.running = frame
            .configurations
            .keys()
            .filter(|name| applied.faults.get(*name).is_none_or(|fault| fault.kept))
            .cloned()
            .collect();
        self.applied_services = applied.services;
    }

    /// The configurations of `frame` that import a plugin that is not installed, each with the
    /// line that says why, once each plugin missing was tried; `None` while the frame waits for
    /// an install. When plugins not tried yet are missing, it installs all of them in one
    /// install, or waits for the install already in flight, and the whole frame waits for it.
    fn plugin_refusals(
        &mut self,
        frame: &Assignment,
        daemon: &dyn Daemon,
    ) -> Option<BTreeMap<String, String>> {
        let missing: BTreeMap<&String, Vec<String>> = frame
            .configurations
            .iter()
            .map(|(name, files)| (name, daemon.missing_plugins(files)))
            .filter(|(_, plugins)| !plugins.is_empty())
            .collect();
        let untried = |plugin: &&String| !self.attempted.contains_key(*plugin);
        let importing: Vec<String> = missing
            .iter()
            .filter(|(_, plugins)| plugins.iter().any(|plugin| untried(&plugin)))
            .map(|(name, _)| (*name).clone())
            .collect();
        if !importing.is_empty() {
            let plugins: Vec<String> = missing
                .values()
                .flatten()
                .filter(untried)
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let imports = match importing.as_slice() {
                [_] => "imports",
                _ => "import",
            };
            let (which, them) = match plugins.as_slice() {
                [_] => ("which is", "it"),
                _ => ("which are", "them"),
            };
            daemon.note(&format!(
                "cloud: {} {imports} {}, {which} not installed; installing {them}",
                importing.join(", "),
                plugins.join(", ")
            ));
            let waiting = Some(Waiting {
                configurations: frame.configurations.keys().cloned().collect(),
                importing,
                plugins: plugins.clone(),
            });
            // One install at a time: two of one plugin would race for its place. This one waits
            // for the install in flight, and starts its own once that ends.
            if let Some(install) = &mut self.install {
                install.waiting = waiting;
            } else {
                self.tickets += 1;
                daemon.install(
                    self.generation,
                    self.tickets,
                    &self.membership.organization,
                    plugins,
                );
                self.install = Some(Install {
                    ticket: self.tickets,
                    waiting,
                });
            }
            return None;
        }
        let refused = missing
            .into_iter()
            .map(|(name, plugins)| {
                let why: Vec<String> = plugins
                    .iter()
                    .map(|plugin| match self.attempted.get(plugin) {
                        Some(Some(problem)) => {
                            format!("plugin `{plugin}` could not be installed: {problem}")
                        }
                        _ => format!("plugin `{plugin}` is not installed"),
                    })
                    .collect();
                (name.clone(), why.join("; "))
            })
            .collect();
        Some(refused)
    }

    /// Records that the configurations in `faults` do not run, each for the line it holds, and
    /// that every other one runs, and says so.
    fn fail(&mut self, faults: BTreeMap<String, String>, daemon: &dyn Daemon) {
        for line in faults.values() {
            daemon.note(&format!("cloud: {line}"));
        }
        self.fault_to(faults);
    }

    /// Sets the configurations whose config does not run and why, and reports the lines to the
    /// server, which shows them on the machine's row; the link sends only a change.
    fn fault_to(&mut self, faults: BTreeMap<String, String>) {
        self.faults = faults;
        if let Some(link) = &self.link {
            link.report(self.fault_line());
        }
    }
}

/// The line that says the configuration `name` does not run, for `why`: a save whose last good
/// config is `kept` running says it runs the one before.
fn fault_of(name: &str, why: &str, kept: bool) -> String {
    if kept {
        format!("{name}'s last save does not run, so it keeps running the one before: {why}")
    } else {
        format!("{name} does not run: {why}")
    }
}

/// The assignment of a machine in no configuration.
fn no_configuration() -> Assignment {
    Assignment {
        limit: 1,
        configurations: BTreeMap::new(),
        unpaid: false,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use afkd_engine::testutil::FakeClock;

    use super::transport::{OpenFault, Session};
    use super::*;

    /// The frame of `configurations`, each a `(name, daemon.afkd)`, one run at once.
    fn frame(configurations: &[(&str, &str)]) -> Assignment {
        Assignment {
            limit: 1,
            configurations: configurations
                .iter()
                .map(|(name, daemon)| {
                    let files = BTreeMap::from([("daemon.afkd".to_owned(), (*daemon).to_owned())]);
                    ((*name).to_owned(), files)
                })
                .collect(),
            unpaid: false,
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
        let develop = frame(&[("develop", "// 監視 one\n")]);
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
                    &names(&["develop"]),
                    &services,
                    &live(&[]),
                    again
                ),
                Apply::Nothing
            );
        }
        // No configuration after no configuration runs nothing either.
        let none = no_configuration();
        assert_eq!(plan(None, &[], &[], &live(&[]), &none), Apply::Nothing);

        // The same configuration with other files is an edit.
        let edited = frame(&[("develop", "// 監視 two\n")]);
        assert_eq!(
            plan(
                Some(&develop),
                &names(&["develop"]),
                &services,
                &live(&["ticker"]),
                &edited
            ),
            Apply::Edit
        );

        // A first configuration, or another while nothing of the old one is live, switches.
        assert_eq!(plan(None, &[], &[], &live(&[]), &develop), Apply::Switch);
        let nightly = frame(&[("nightly", "// 夜\n")]);
        assert_eq!(
            plan(
                Some(&develop),
                &names(&["develop"]),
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
                    &names(&["develop"]),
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
        /// What the next reload applies; `None` refuses it for `refusal`.
        applies: Option<Applied>,
        refusal: String,
        /// The plugins each `daemon.afkd` text imports.
        imports: BTreeMap<String, Vec<String>>,
        /// The plugins installed.
        installed: HashSet<String>,
        /// The plugins whose removal is refused, and why.
        pinned: BTreeMap<String, String>,
        /// The plugins installed for an organization's configurations, and its name.
        marked: Mutex<BTreeMap<String, String>>,
        calls: Mutex<Vec<String>>,
        notes: Mutex<Vec<String>>,
    }

    impl Recorder {
        fn calls(&self) -> Vec<String> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }

        fn notes(&self) -> Vec<String> {
            std::mem::take(&mut *self.notes.lock().unwrap())
        }

        /// Marks `plugin` as installed for `organization`'s configurations.
        fn mark(&self, plugin: &str, organization: &str) {
            self.marked
                .lock()
                .unwrap()
                .insert(plugin.to_owned(), organization.to_owned());
        }
    }

    impl Daemon for Recorder {
        fn reload(&mut self, source: ConfigSource<'_>) -> Result<Applied, String> {
            let call = match source {
                ConfigSource::Files(path) => format!("reload files {}", path.display()),
                ConfigSource::Cloud {
                    configurations,
                    refused,
                    ..
                } => configurations
                    .iter()
                    .map(|(name, files)| match refused.get(name) {
                        Some(why) => format!("refuse configuration {name}: {why}"),
                        None => {
                            format!("reload configuration {name} {:?}", files.get("daemon.afkd"))
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("; "),
                ConfigSource::Nothing(_) => "reload nothing".to_owned(),
            };
            self.calls.lock().unwrap().push(call);
            match source {
                ConfigSource::Nothing(_) => Ok(Applied::default()),
                _ => self.applies.clone().ok_or_else(|| self.refusal.clone()),
            }
        }

        fn missing_plugins(&self, files: &BTreeMap<String, String>) -> Vec<String> {
            files
                .get("daemon.afkd")
                .and_then(|text| self.imports.get(text))
                .into_iter()
                .flatten()
                .filter(|plugin| !self.installed.contains(*plugin))
                .cloned()
                .collect()
        }

        fn install(&self, generation: u64, ticket: u64, _: &str, plugins: Vec<String>) {
            self.calls.lock().unwrap().push(format!(
                "install {generation}.{ticket} {}",
                plugins.join(" ")
            ));
        }

        fn placed(&self, organization: &str) -> Vec<String> {
            self.marked
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, of)| *of == organization)
                .map(|(plugin, _)| plugin.clone())
                .collect()
        }

        fn uninstall(&self, plugin: &str) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("uninstall {plugin}"));
            if let Some(why) = self.pinned.get(plugin) {
                return Err(why.clone());
            }
            self.marked.lock().unwrap().remove(plugin);
            Ok(())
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

        fn note(&self, line: &str) {
            self.notes.lock().unwrap().push(line.to_owned());
        }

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
        let develop = frame(&[("develop", "// 監視\n")]);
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
            LinkEvent::Assignment(frame(&[("develop", "a")])),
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
            ..Applied::default()
        });
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "b")])),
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
            LinkEvent::Assignment(frame(&[("develop", "c")])),
            &mut daemon,
        );
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "c")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["reload configuration develop Some(\"c\")"]);
        assert_eq!(machine.running, ["develop"]);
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
            LinkEvent::Assignment(frame(&[("develop", "a")])),
            &mut daemon,
        );
        daemon.calls();

        // Another configuration while `builder` runs: stop it, run nothing, wait.
        daemon.live = live(&["builder"]);
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("nightly", "n")])),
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
        assert_eq!(machine.running, Vec::<String>::new());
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
            LinkEvent::Assignment(frame(&[("develop", "a")])),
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
            LinkEvent::Assignment(frame(&[("develop", "a")])),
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
        assert_eq!(machine.running, ["develop"]);
    }

    #[test]
    fn a_reapply_during_a_drain_applies_nothing_early() {
        let (mut machine, mut daemon) = draining_builder();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("nightly", "n")])),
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
            LinkEvent::Assignment(frame(&[("develop", "a")])),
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
            LinkEvent::Assignment(limited(frame(&[("develop", "// 監視\n")]), 2)),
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
        let develop = frame(&[("develop", "// 監視\n")]);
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
            LinkEvent::Assignment(limited(frame(&[("nightly", "n")]), 2)),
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
            LinkEvent::Assignment(limited(frame(&[("develop", "a")]), 4)),
            &mut daemon,
        );
        daemon.calls();
        daemon.live = live(&["ticker"]);
        machine.leave(&daemon);
        assert_eq!(daemon.calls(), ["limit none", "stop ticker"]);
    }

    /// [`ticking`], whose `daemon.afkd` texts `jobs` and `jobs-2` import `@acme/jobs` and `notes`
    /// imports `@acme/notes`, neither installed.
    fn importing() -> Recorder {
        let imports = [
            ("jobs", "@acme/jobs"),
            ("jobs-2", "@acme/jobs"),
            ("notes", "@acme/notes"),
        ];
        Recorder {
            imports: imports
                .into_iter()
                .map(|(text, plugin)| (text.to_owned(), vec![plugin.to_owned()]))
                .collect(),
            ..ticking()
        }
    }

    /// An install that placed `plugin`.
    fn placed(plugin: &str) -> Vec<Installed> {
        vec![Installed {
            plugin: plugin.to_owned(),
            outcome: InstallOutcome::Placed("1.2.0".to_owned()),
        }]
    }

    /// An install of `plugin` that failed for `problem`.
    fn failed(plugin: &str, problem: &str) -> Vec<Installed> {
        vec![Installed {
            plugin: plugin.to_owned(),
            outcome: InstallOutcome::Failed(problem.to_owned()),
        }]
    }

    /// What the machine says it installs: the configuration and the plugins.
    fn installing(machine: &Machine) -> Option<(String, Vec<String>)> {
        machine
            .status()
            .installing
            .map(|install| (install.configuration, install.plugins))
    }

    /// The index's word on a name it does not list.
    const UNLISTED: &str =
        "no plugin named `@acme/jobs` is listed in the index at https://afkd.sh/plugins.json";

    #[test]
    fn a_save_importing_a_missing_plugin_installs_it_before_it_reloads() {
        let mut daemon = importing();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "a")])),
            &mut daemon,
        );
        daemon.calls();
        daemon.live = live(&["ticker"]);

        // The save asks for the install and reloads nothing: `ticker` runs on.
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "jobs")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["install 3.1 @acme/jobs"]);
        assert_eq!(
            installing(&machine),
            Some(("develop".to_owned(), names(&["@acme/jobs"])))
        );
        assert_eq!(machine.status().configuration.as_deref(), Some("develop"));
        assert_eq!(
            daemon.notes(),
            ["cloud: develop imports @acme/jobs, which is not installed; installing it"]
        );

        // A save during the install waits for it, and is the one reloaded once it ends.
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "jobs-2")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), Vec::<String>::new());
        daemon.installed.insert("@acme/jobs".to_owned());
        daemon.applies = Some(Applied {
            services: names(&["ticker", "nightly"]),
            autostart: names(&["ticker", "nightly"]),
            added: names(&["nightly"]),
            stale: names(&["ticker"]),
            ..Applied::default()
        });
        machine.on_installed(3, 1, placed("@acme/jobs"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration develop Some(\"jobs-2\")",
                "start nightly",
                "restart ticker"
            ]
        );
        assert_eq!(daemon.notes(), ["cloud: installed @acme/jobs 1.2.0"]);
        assert_eq!((installing(&machine), machine.status().fault), (None, None));
    }

    #[test]
    fn a_machine_whose_first_frame_imports_a_missing_plugin_installs_it_then_arms_it() {
        // A machine that joins, or a daemon that restarts, starts from no configuration.
        let mut daemon = importing();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "jobs")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["limit 1", "install 3.1 @acme/jobs"]);
        let status = machine.status();
        assert_eq!(status.configuration, None);
        assert_eq!(
            installing(&machine),
            Some(("develop".to_owned(), names(&["@acme/jobs"])))
        );

        daemon.installed.insert("@acme/jobs".to_owned());
        machine.on_installed(3, 1, placed("@acme/jobs"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration develop Some(\"jobs\")",
                "start ticker"
            ]
        );
        assert_eq!(installing(&machine), None);
        assert_eq!(machine.status().configuration.as_deref(), Some("develop"));
    }

    #[test]
    fn a_configuration_put_in_after_a_drain_installs_its_plugin_once_it_settles() {
        let (mut machine, mut daemon) = draining_builder();
        daemon
            .imports
            .insert("nightly-jobs".to_owned(), vec!["@acme/jobs".to_owned()]);
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("nightly", "nightly-jobs")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), Vec::<String>::new(), "builder still runs");

        daemon.live = live(&[]);
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), ["forget builder", "install 3.1 @acme/jobs"]);
        daemon.installed.insert("@acme/jobs".to_owned());
        machine.on_installed(3, 1, placed("@acme/jobs"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration nightly Some(\"nightly-jobs\")",
                "start builder"
            ]
        );
        assert_eq!(machine.running, ["nightly"]);
    }

    #[test]
    fn a_refused_credential_during_an_install_stops_the_services_at_once() {
        // A revoked key, a frame for no configuration and a move each stop `ticker` at once, as
        // without an install.
        let switched = [
            "forget ticker",
            "reload configuration nightly Some(\"b\")",
            "start ticker",
        ];
        let events = [
            (LinkEvent::Refused, &["forget ticker"][..]),
            (
                LinkEvent::Assignment(no_configuration()),
                &["forget ticker"][..],
            ),
            (
                LinkEvent::Assignment(frame(&[("nightly", "b")])),
                &switched[..],
            ),
        ];
        for (event, settled) in events {
            let shown = format!("{event:?}");
            let mut daemon = importing();
            let mut machine = machine();
            machine.on_event(
                3,
                LinkEvent::Assignment(frame(&[("develop", "a")])),
                &mut daemon,
            );
            daemon.live = live(&["ticker"]);
            machine.on_event(
                3,
                LinkEvent::Assignment(frame(&[("develop", "jobs")])),
                &mut daemon,
            );
            daemon.calls();
            daemon.notes();

            machine.on_event(3, event, &mut daemon);
            assert_eq!(daemon.calls(), ["stop ticker", "reload nothing"], "{shown}");
            assert!(
                daemon.notes().contains(
                    &"cloud: develop is no longer this machine's configuration; its plugin \
                      install is not waited for"
                        .to_owned()
                ),
                "{shown}"
            );
            assert_eq!(installing(&machine), None, "{shown}");

            // Once `ticker` settles, a move runs `nightly`, which needs no plugin.
            daemon.live = live(&[]);
            machine.settle(&mut daemon);
            assert_eq!(daemon.calls(), settled, "{shown}");

            // The install ends later: it reloads and starts nothing, and only records.
            daemon.installed.insert("@acme/jobs".to_owned());
            machine.on_installed(3, 1, placed("@acme/jobs"), &mut daemon);
            assert_eq!(daemon.calls(), Vec::<String>::new(), "{shown}");
            assert_eq!(machine.attempted.get("@acme/jobs"), Some(&None), "{shown}");
        }
    }

    #[test]
    fn a_move_during_an_install_waits_for_the_thread_and_then_installs_its_own() {
        let mut daemon = importing();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "jobs")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["limit 1", "install 3.1 @acme/jobs"]);

        // Nothing is live, so the move switches at once, and its own plugin waits for the
        // thread in flight rather than starting a second one.
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("nightly", "notes")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), Vec::<String>::new());
        assert_eq!(
            installing(&machine),
            Some(("nightly".to_owned(), names(&["@acme/notes"])))
        );

        machine.on_installed(3, 1, placed("@acme/jobs"), &mut daemon);
        assert_eq!(daemon.calls(), ["install 3.2 @acme/notes"]);
        daemon.installed.insert("@acme/notes".to_owned());
        machine.on_installed(3, 2, placed("@acme/notes"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration nightly Some(\"notes\")",
                "start ticker"
            ]
        );
    }

    /// A machine running `媒体 builds`, whose save importing `@acme/jobs` failed to install it.
    fn failed_install() -> (Machine, Recorder) {
        let mut daemon = importing();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("媒体 builds", "a")])),
            &mut daemon,
        );
        daemon.live = live(&["ticker"]);
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("媒体 builds", "jobs")])),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls().last().map(String::as_str),
            Some("install 3.1 @acme/jobs")
        );
        machine.on_installed(3, 1, failed("@acme/jobs", UNLISTED), &mut daemon);
        (machine, daemon)
    }

    #[test]
    fn a_plugin_that_fails_to_install_is_named_and_not_fetched_again() {
        let (mut machine, mut daemon) = failed_install();
        // The config before runs on: no reload, no stop, no restart.
        assert_eq!(daemon.calls(), Vec::<String>::new());
        let fault = format!(
            "媒体 builds's last save does not run, so it keeps running the one before: plugin \
             `@acme/jobs` could not be installed: {UNLISTED}"
        );
        assert_eq!(machine.status().fault.as_deref(), Some(fault.as_str()));
        assert_eq!(
            machine.status().configuration.as_deref(),
            Some("媒体 builds")
        );
        assert!(daemon.notes().contains(&format!("cloud: {fault}")));

        // A reconnect resends the same frame: nothing is fetched again.
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("媒体 builds", "jobs")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), Vec::<String>::new());
        assert_eq!(machine.status().fault.as_deref(), Some(fault.as_str()));
    }

    #[test]
    fn a_new_save_or_a_reload_tries_a_failed_plugin_again() {
        let (mut machine, mut daemon) = failed_install();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("媒体 builds", "jobs-2")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["install 3.2 @acme/jobs"]);
        machine.on_installed(3, 2, failed("@acme/jobs", UNLISTED), &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());

        machine.reapply(&mut daemon);
        assert_eq!(daemon.calls(), ["install 3.3 @acme/jobs"]);
    }

    #[test]
    fn a_source_that_installs_another_name_is_not_fetched_again() {
        // The install says it placed a plugin, and the import still misses: a fault, no loop.
        for outcome in [
            InstallOutcome::Placed("1.2.0".to_owned()),
            InstallOutcome::Present,
        ] {
            let mut daemon = importing();
            let mut machine = machine();
            machine.on_event(
                3,
                LinkEvent::Assignment(frame(&[("develop", "jobs")])),
                &mut daemon,
            );
            daemon.calls();
            let results = vec![Installed {
                plugin: "@acme/jobs".to_owned(),
                outcome: outcome.clone(),
            }];
            machine.on_installed(3, 1, results, &mut daemon);
            assert_eq!(daemon.calls(), Vec::<String>::new(), "{outcome:?}");
            assert_eq!(
                machine.status().fault.as_deref(),
                Some("develop does not run: plugin `@acme/jobs` is not installed"),
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn a_refused_reload_is_the_fault_and_a_good_one_clears_it() {
        let refusal = "tools/tools.afkd:4:3: error: unknown setting \"evrey\" for \
                       service(interval)";
        let mut daemon = Recorder {
            refusal: refusal.to_owned(),
            ..Recorder::default()
        };
        let mut machine = machine();
        let develop = |text: &str| LinkEvent::Assignment(frame(&[("develop", text)]));

        // A first configuration that does not load does not run.
        machine.on_event(3, develop("a"), &mut daemon);
        assert_eq!(
            machine.status().fault,
            Some(format!("develop does not run: {refusal}"))
        );
        // Taken out of it, the word on it goes, though nothing reloads.
        machine.on_event(3, LinkEvent::Assignment(no_configuration()), &mut daemon);
        assert_eq!(machine.status().fault, None);

        // A save that loads clears it; one that does not keeps the one before running.
        machine.on_event(3, develop("a"), &mut daemon);
        assert!(machine.status().fault.is_some());
        daemon.applies = ticking().applies;
        machine.on_event(3, develop("b"), &mut daemon);
        assert_eq!(machine.status().fault, None);
        daemon.applies = None;
        machine.on_event(3, develop("c"), &mut daemon);
        assert_eq!(
            machine.status().fault,
            Some(format!(
                "develop's last save does not run, so it keeps running the one before: \
                 {refusal}"
            ))
        );
        // A frame for no configuration applies, and clears it.
        machine.on_event(3, LinkEvent::Assignment(no_configuration()), &mut daemon);
        assert_eq!(machine.status().fault, None);
    }

    #[test]
    fn a_configuration_the_reload_faults_is_the_fault_and_kept_says_what_runs() {
        let why = "daemon.afkd:5:9: error: invalid duration `soon` — 監視";
        let faulted = |kept: bool, services: &[&str]| Applied {
            services: names(services),
            faults: BTreeMap::from([(
                "develop".to_owned(),
                ConfigurationFault {
                    why: why.to_owned(),
                    kept,
                },
            )]),
            ..Applied::default()
        };
        let mut daemon = Recorder {
            applies: Some(faulted(false, &[])),
            ..Recorder::default()
        };
        let mut machine = machine();
        let develop = |text: &str| LinkEvent::Assignment(frame(&[("develop", text)]));

        // An applied reload that runs nothing of the configuration: it does not run, and the
        // machine runs no configuration.
        machine.on_event(3, develop("a"), &mut daemon);
        assert_eq!(
            machine.status().fault,
            Some(format!("develop does not run: {why}"))
        );
        assert_eq!(machine.status().configuration, None);

        // One that runs it, then a save it keeps the one before for.
        daemon.applies = ticking().applies;
        machine.on_event(3, develop("b"), &mut daemon);
        assert_eq!(machine.status().fault, None);
        daemon.applies = Some(faulted(true, &["develop/ticker"]));
        machine.on_event(3, develop("c"), &mut daemon);
        assert_eq!(
            machine.status().fault,
            Some(format!(
                "develop's last save does not run, so it keeps running the one before: {why}"
            ))
        );
        assert_eq!(machine.status().configuration.as_deref(), Some("develop"));
    }

    #[test]
    fn an_install_that_ends_after_a_leave_or_of_an_old_ticket_is_dropped() {
        let mut daemon = importing();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "jobs")])),
            &mut daemon,
        );
        daemon.calls();
        daemon.installed.insert("@acme/jobs".to_owned());

        // Of a link already replaced, or a ticket not in flight: nothing is taken.
        machine.on_installed(2, 1, placed("@acme/jobs"), &mut daemon);
        machine.on_installed(3, 7, placed("@acme/jobs"), &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());
        assert!(installing(&machine).is_some());
        assert!(machine.attempted.is_empty());

        machine.on_installed(3, 1, placed("@acme/jobs"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration develop Some(\"jobs\")",
                "start ticker"
            ]
        );
    }

    #[test]
    fn plan_reads_a_frame_of_several_configurations_whole() {
        let both = frame(&[("develop", "// 監視 one\n"), ("ops", "// 運用 one\n")]);
        let configurations = names(&["develop", "ops"]);
        let services = names(&["develop/builder", "ops/builder"]);

        // One configuration's files changed: one edit of both.
        let edited = frame(&[("develop", "// 監視 two\n"), ("ops", "// 運用 one\n")]);
        assert_eq!(
            plan(
                Some(&both),
                &configurations,
                &services,
                &live(&["ops/builder"]),
                &edited
            ),
            Apply::Edit
        );
        // Only the limit changed: nothing reloads.
        assert_eq!(
            plan(
                Some(&both),
                &configurations,
                &services,
                &live(&["ops/builder"]),
                &limited(both.clone(), 4)
            ),
            Apply::Nothing
        );
        // A configuration dropped while a service is live: the whole set drains.
        let develop = frame(&[("develop", "// 監視 one\n")]);
        assert_eq!(
            plan(
                Some(&both),
                &configurations,
                &services,
                &live(&["ops/builder", "develop/builder.2"]),
                &develop
            ),
            Apply::Drain {
                stop: names(&["develop/builder", "ops/builder"])
            }
        );
        // One added while nothing is live: the set switches.
        assert_eq!(
            plan(
                Some(&develop),
                &names(&["develop"]),
                &names(&["develop/builder"]),
                &live(&[]),
                &both
            ),
            Apply::Switch
        );
    }

    #[test]
    fn a_frame_of_two_faults_only_the_one_that_does_not_run_and_arms_the_other() {
        let why = "daemon.afkd:5:9: error: invalid duration `soon` — 運用";
        let fault = |why: &str, kept: bool| ConfigurationFault {
            why: why.to_owned(),
            kept,
        };
        let mut daemon = Recorder {
            applies: Some(Applied {
                services: names(&["develop/builder"]),
                autostart: names(&["develop/builder"]),
                added: names(&["develop/builder"]),
                faults: BTreeMap::from([("ops".to_owned(), fault(why, false))]),
                ..Applied::default()
            }),
            ..Recorder::default()
        };
        let mut machine = machine();
        let sent = |develop: &str, ops: &str| {
            LinkEvent::Assignment(frame(&[("develop", develop), ("ops", ops)]))
        };

        // Both are sent and `ops` does not load: `develop` runs, and the fault names `ops` alone.
        machine.on_event(3, sent("// 監視\n", "soon"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "limit 1",
                "reload configuration develop Some(\"// 監視\\n\"); reload configuration ops \
                 Some(\"soon\")",
                "start develop/builder"
            ]
        );
        let line = format!("ops does not run: {why}");
        assert_eq!(machine.status().fault.as_deref(), Some(line.as_str()));
        assert_eq!(machine.status().configuration.as_deref(), Some("develop"));
        assert_eq!(daemon.notes(), [format!("cloud: {line}")]);

        // A save that mends `ops` is an edit of both: `ops`'s service arms, and both run.
        daemon.live = live(&["develop/builder"]);
        daemon.applies = Some(Applied {
            services: names(&["develop/builder", "ops/builder"]),
            autostart: names(&["develop/builder", "ops/builder"]),
            added: names(&["ops/builder"]),
            ..Applied::default()
        });
        machine.on_event(3, sent("// 監視\n", "1h"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration develop Some(\"// 監視\\n\"); reload configuration ops \
                 Some(\"1h\")",
                "start ops/builder"
            ]
        );
        assert_eq!(machine.status().fault, None);
        assert_eq!(
            machine.status().configuration.as_deref(),
            Some("develop, ops")
        );

        // A save that breaks both keeps each running on the one before, each line said.
        let other = "daemon.afkd:2:1: error: unknown setting `evrey` — 監視";
        daemon.applies = Some(Applied {
            services: names(&["develop/builder", "ops/builder"]),
            faults: BTreeMap::from([
                ("develop".to_owned(), fault(other, true)),
                ("ops".to_owned(), fault(why, true)),
            ]),
            ..Applied::default()
        });
        machine.on_event(3, sent("evrey", "soon"), &mut daemon);
        assert_eq!(
            machine.status().fault,
            Some(format!(
                "develop's last save does not run, so it keeps running the one before: {other}; \
                 ops's last save does not run, so it keeps running the one before: {why}"
            ))
        );
        assert_eq!(
            machine.status().configuration.as_deref(),
            Some("develop, ops")
        );
    }

    #[test]
    fn a_plugin_missing_in_one_configuration_holds_the_frame_then_refuses_that_one_alone() {
        let mut daemon = importing();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "a"), ("ops", "jobs")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["limit 1", "install 3.1 @acme/jobs"]);
        assert_eq!(
            installing(&machine),
            Some(("ops".to_owned(), names(&["@acme/jobs"])))
        );
        assert_eq!(
            daemon.notes(),
            ["cloud: ops imports @acme/jobs, which is not installed; installing it"]
        );

        // It cannot be installed: `develop` loads, and `ops` is refused for it alone.
        let why = format!("plugin `@acme/jobs` could not be installed: {UNLISTED}");
        daemon.applies = Some(Applied {
            faults: BTreeMap::from([(
                "ops".to_owned(),
                ConfigurationFault {
                    why: why.clone(),
                    kept: false,
                },
            )]),
            ..ticking().applies.unwrap_or_default()
        });
        machine.on_installed(3, 1, failed("@acme/jobs", UNLISTED), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                format!(
                    "reload configuration develop Some(\"a\"); refuse configuration ops: {why}"
                ),
                "start ticker".to_owned()
            ]
        );
        assert_eq!(
            machine.status().fault,
            Some(format!("ops does not run: {why}"))
        );
        assert_eq!(machine.status().configuration.as_deref(), Some("develop"));
    }

    #[test]
    fn plugins_missing_in_two_configurations_install_together_and_refuse_both_unreloaded() {
        let mut daemon = importing();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "notes"), ("ops", "jobs")])),
            &mut daemon,
        );
        assert_eq!(
            daemon.calls(),
            ["limit 1", "install 3.1 @acme/jobs @acme/notes"]
        );
        assert_eq!(
            installing(&machine),
            Some((
                "develop, ops".to_owned(),
                names(&["@acme/jobs", "@acme/notes"])
            ))
        );
        assert_eq!(
            daemon.notes(),
            [
                "cloud: develop, ops import @acme/jobs, @acme/notes, which are not installed; \
                 installing them"
            ]
        );

        // Neither can be installed: nothing reloads, and each says why.
        let mut results = failed("@acme/jobs", UNLISTED);
        results.extend(failed("@acme/notes", "the source is gone"));
        machine.on_installed(3, 1, results, &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());
        assert_eq!(
            machine.status().fault,
            Some(format!(
                "develop does not run: plugin `@acme/notes` could not be installed: the source \
                 is gone; ops does not run: plugin `@acme/jobs` could not be installed: \
                 {UNLISTED}"
            ))
        );
        assert_eq!(machine.status().configuration, None);
    }

    /// The frame of an organization not paid for, as the server sends it.
    fn unpaid() -> Assignment {
        Assignment {
            unpaid: true,
            ..no_configuration()
        }
    }

    /// The note of an organization that turned unpaid.
    const NOT_PAID: &str = "cloud: acme is not paid for; this machine runs nothing until it is";

    #[test]
    fn an_unpaid_frame_drains_then_drops_the_config_and_its_plugins_and_a_paid_one_runs_again() {
        let mut daemon = importing();
        let mut machine = machine();
        let develop = frame(&[("develop", "jobs")]);
        machine.on_event(3, LinkEvent::Assignment(develop.clone()), &mut daemon);
        daemon.installed.insert("@acme/jobs".to_owned());
        daemon.mark("@acme/jobs", "acme");
        machine.on_installed(3, 1, placed("@acme/jobs"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "limit 1",
                "install 3.1 @acme/jobs",
                "reload configuration develop Some(\"jobs\")",
                "start ticker"
            ]
        );
        daemon.notes();

        // Unpaid while `ticker` runs: stop it, run nothing, and keep the plugin until it settles.
        daemon.live = live(&["ticker"]);
        machine.on_event(3, LinkEvent::Assignment(unpaid()), &mut daemon);
        assert_eq!(daemon.calls(), ["stop ticker", "reload nothing"]);
        assert!(machine.is_pending());
        assert_eq!(daemon.notes(), [NOT_PAID]);
        let status = machine.status();
        assert_eq!((status.unpaid, status.configuration), (true, None));
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new(), "ticker still runs");

        // Once its run finished, the service goes, then the plugin placed for it.
        daemon.live = live(&[]);
        machine.settle(&mut daemon);
        assert_eq!(daemon.calls(), ["forget ticker", "uninstall @acme/jobs"]);
        assert_eq!(
            daemon.notes(),
            ["cloud: removed @acme/jobs, installed for acme's configurations"]
        );
        daemon.installed.remove("@acme/jobs");

        // Unpaid again, even with configurations in the frame, is no news: nothing runs.
        let unpaid_develop = Assignment {
            unpaid: true,
            ..develop.clone()
        };
        machine.on_event(3, LinkEvent::Assignment(unpaid_develop), &mut daemon);
        machine.reapply(&mut daemon);
        assert_eq!(daemon.calls(), ["reload nothing"], "the reapply alone");
        assert_eq!(daemon.notes(), Vec::<String>::new());
        assert!(machine.status().unpaid);

        // Paid again: the configuration installs its plugin anew, then runs.
        machine.on_event(3, LinkEvent::Assignment(develop), &mut daemon);
        assert_eq!(daemon.calls(), ["install 3.2 @acme/jobs"]);
        assert_eq!(
            daemon.notes(),
            [
                "cloud: acme is paid for again",
                "cloud: develop imports @acme/jobs, which is not installed; installing it"
            ]
        );
        assert!(!machine.status().unpaid);
        daemon.installed.insert("@acme/jobs".to_owned());
        machine.on_installed(3, 2, placed("@acme/jobs"), &mut daemon);
        assert_eq!(
            daemon.calls(),
            [
                "reload configuration develop Some(\"jobs\")",
                "start ticker"
            ]
        );
        assert_eq!(machine.status().configuration.as_deref(), Some("develop"));
    }

    #[test]
    fn an_install_that_ends_while_unpaid_removes_what_it_placed() {
        let mut daemon = importing();
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "jobs")])),
            &mut daemon,
        );
        assert_eq!(daemon.calls(), ["limit 1", "install 3.1 @acme/jobs"]);

        // Nothing runs yet, so nothing drains, and the install is waited for no more.
        machine.on_event(3, LinkEvent::Assignment(unpaid()), &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());
        assert_eq!(installing(&machine), None);
        daemon.notes();
        daemon.mark("@acme/jobs", "acme");
        machine.on_installed(3, 1, placed("@acme/jobs"), &mut daemon);
        assert_eq!(daemon.calls(), ["uninstall @acme/jobs"], "and no reload");
        assert_eq!(
            daemon.notes(),
            [
                "cloud: installed @acme/jobs 1.2.0",
                "cloud: removed @acme/jobs, installed for acme's configurations"
            ]
        );
    }

    #[test]
    fn a_plugin_whose_removal_is_refused_stays_and_is_not_tried_again() {
        let why = "plugin `@acme/jobs` is a conf pack the config still imports — \
                   `/home/orbit/.config/afkd/daemon.afkd:2` imports `@acme/jobs`; take the \
                   `import` out first, then try again";
        let mut daemon = importing();
        daemon
            .pinned
            .insert("@acme/jobs".to_owned(), why.to_owned());
        let mut machine = machine();
        machine.on_event(
            3,
            LinkEvent::Assignment(frame(&[("develop", "jobs")])),
            &mut daemon,
        );
        daemon.installed.insert("@acme/jobs".to_owned());
        daemon.mark("@acme/jobs", "acme");
        machine.on_installed(3, 1, placed("@acme/jobs"), &mut daemon);
        daemon.calls();
        daemon.notes();

        // Nothing is live, so the config goes at once, and the plugin with it.
        machine.on_event(3, LinkEvent::Assignment(unpaid()), &mut daemon);
        assert_eq!(daemon.calls(), ["reload nothing", "uninstall @acme/jobs"]);
        assert_eq!(
            daemon.notes(),
            [
                NOT_PAID.to_owned(),
                format!("cloud: @acme/jobs could not be removed: {why}")
            ]
        );
        machine.reapply(&mut daemon);
        assert_eq!(daemon.calls(), ["reload nothing"]);
    }

    #[test]
    fn a_plugin_an_earlier_daemon_installed_for_the_organization_goes_when_it_is_not_paid_for() {
        let why = "plugin `@acme/pinned` is a conf pack the config still imports — \
                   `/home/orbit/.config/afkd/daemon.afkd:3` imports `@acme/pinned`; take the \
                   `import` out first, then try again";
        let mut daemon = ticking();
        daemon
            .pinned
            .insert("@acme/pinned".to_owned(), why.to_owned());
        // Placed by the process before this one, which this machine never saw install anything.
        daemon.mark("@acme/jobs", "acme");
        daemon.mark("@acme/notes", "zz99");
        daemon.mark("@acme/pinned", "acme");
        let mut machine = machine();
        let refused = format!("cloud: @acme/pinned could not be removed: {why}");

        // Only the plugins marked for this organization go; a refused one stays, said why.
        machine.on_event(3, LinkEvent::Assignment(unpaid()), &mut daemon);
        assert_eq!(
            daemon.calls(),
            ["limit 1", "uninstall @acme/jobs", "uninstall @acme/pinned"]
        );
        assert_eq!(
            daemon.notes(),
            [
                NOT_PAID.to_owned(),
                "cloud: removed @acme/jobs, installed for acme's configurations".to_owned(),
                refused.clone()
            ]
        );

        // The refused one is not tried again while the organization stays unpaid.
        machine.reapply(&mut daemon);
        assert_eq!(daemon.calls(), ["reload nothing"]);
        assert_eq!(daemon.notes(), Vec::<String>::new());

        // Turning unpaid anew tries it once more.
        machine.on_event(3, LinkEvent::Assignment(no_configuration()), &mut daemon);
        assert_eq!(daemon.calls(), Vec::<String>::new());
        assert_eq!(daemon.notes(), ["cloud: acme is paid for again"]);
        machine.on_event(3, LinkEvent::Assignment(unpaid()), &mut daemon);
        assert_eq!(daemon.calls(), ["uninstall @acme/pinned"]);
        assert_eq!(daemon.notes(), [NOT_PAID.to_owned(), refused]);
    }

    #[test]
    fn a_refused_credential_keeps_the_word_on_payment() {
        let mut daemon = ticking();
        let mut machine = machine();
        machine.on_event(3, LinkEvent::Assignment(unpaid()), &mut daemon);
        assert_eq!(daemon.notes(), [NOT_PAID]);
        machine.on_event(3, LinkEvent::Refused, &mut daemon);
        assert!(
            !daemon.notes().iter().any(|note| note.contains("paid for")),
            "a refused credential is not a payment"
        );
        assert!(machine.status().unpaid);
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
                fault: None,
                installing: None,
                unpaid: false,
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
            LinkEvent::Assignment(limited(frame(&[("媒体 builds", "// 監視\n")]), 2)),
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

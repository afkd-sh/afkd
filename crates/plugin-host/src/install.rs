//! The three install verbs: `afkd install`, `afkd update` and `afkd uninstall`, the only writer of
//! the plugins tree. They are reachable from an operator's terminal, [`install_plugin`] from a
//! daemon joined to an organization, for each plugin its configuration imports that is not
//! installed, and [`update_imported`] from such a daemon, for a plugin a member of the organization
//! updates; no config key, and no reload of a daemon on its own files, calls here. Placement is
//! atomic: every fetch lands in a staging directory, is validated there, and arrives by one
//! `rename(2)`; any early return, a panic included, drops [`StagingDir`] and clears it. A plugin
//! arrives finished, holding only what it runs, and nothing on this host compiles it: a manifest
//! declaring `build` is refused. Installing places a stranger's executable, and nothing but the
//! operator typing the source, or joining an organization whose members write the imports, stands
//! in the way. A bare name resolves through the index first, once, and never for `uninstall`;
//! `update` uses the recorded source, save the one bounded lookup that moves a plugin an older afkd
//! installed as source onto its finished release ([`legacy_source`]). An unscoped plugin installs
//! under `@local`. `update` refuses a held plugin only when the config would not load against its
//! new version, a joined daemon's when it adds a load error to a configuration importing it, and
//! never touches a plugin's state directory; `uninstall` refuses while a service holds one of the
//! plugin's kinds, and otherwise takes its state directory with it. A joined daemon's install marks
//! the plugin as installed for its organization's configurations ([`INSTALLED_FOR_FILENAME`]), and
//! `update` keeps the mark.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use afkd_engine::process::ProcessGroups;
use afkd_engine::sandbox::SandboxStack;
use afkd_lang::{nearest_keyword, AgentDecl};
use afkd_system::{ChildProcessGroups, SpawnSpec};
use afkd_wire::paths::{anchor_unset, config_dir, Family, ENTRY_FILENAME, PLUGINS_SUBDIR_LEAF};

use crate::fetch::{fetch_into, FetchFault, PluginSource};
use crate::pluginindex::{index_url, is_name, resolve, IndexFault};
use crate::plugins::{
    install_name, installed_state_root, is_plugin_name, manifest_facts, same_plugin,
    state_dir_under, InstalledPlugin, ManifestFacts, Plugins, PluginsRoot, RefusedPlugin,
    MANIFEST_FILENAME,
};
use crate::reach::{collect_reachable_refs, ReachableRefs, Within};

/// The staging root's leaf, under the config directory rather than the plugins root, where
/// a concurrent `afkd plugins` would report a staged manifest; the same filesystem, so the
/// final `rename(2)` is atomic.
pub const STAGING_LEAF: &str = ".plugin-staging";

/// The file in a placed plugin's directory that says a daemon joined to an organization
/// installed it for the organization's configurations: it holds the organization's name.
pub const INSTALLED_FOR_FILENAME: &str = ".afkd-installed-for";

/// Whom a plugin is installed for, which decides whether an organization not paid for may
/// remove it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstalledFor<'a> {
    /// The operator, by `afkd install`: only `afkd uninstall` removes it.
    Operator,
    /// The configurations of the organization named, by a daemon joined to it.
    Organization(&'a str),
}

/// A successful `afkd install`, as data: the CLI owns the wording and the streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallReport {
    /// The install name, also its directory: an unscoped one under `@local`.
    pub name: String,
    /// The version its manifest declares.
    pub version: String,
    /// What it is: `provider`, `companion` or `conf-pack`.
    pub shape: String,
    /// The source as recorded: a URL verbatim, a local path canonicalised.
    pub source: String,
}

/// A step of an install or update as it happens, on the calling thread. A phase has no end
/// event: the next phase, the report or the error ends it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallProgress {
    /// A bare name is being looked up in the index at `index`.
    Resolving {
        /// The name as the operator typed it.
        name: String,
        /// The index URL.
        index: String,
    },
    /// A local directory is being copied into staging.
    Copying {
        /// The path as the source holds it.
        path: String,
    },
    /// A git remote is being cloned.
    Cloning {
        /// The remote.
        url: String,
    },
    /// A tarball's response headers are in and its body is about to stream.
    Downloading {
        /// The URL requested.
        url: String,
        /// The stated body length, unless it is being decompressed; `None` otherwise.
        total: Option<u64>,
    },
    /// Tarball bytes read so far, at most once per 64 KiB and once at the end.
    Downloaded {
        /// The running count.
        bytes: u64,
    },
}

/// A successful `afkd uninstall`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallReport {
    /// The plugin that was removed.
    pub name: String,
    /// Advisory sentences for stderr: that the config of record could not be read, or that
    /// afkd's state directory could not be named, so the plugin's was left.
    pub warnings: Vec<String>,
}

/// How one plugin fared in an `afkd update`. Each plugin is attempted whatever befell the
/// last, or the no-argument form would be inert on exactly the hosts it is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOutcome {
    /// It advanced from one version to another.
    Advanced {
        /// The version that was installed.
        from: String,
        /// The version now installed.
        to: String,
    },
    /// Its installed manifest did not load, and a fetched version that does replaced it. No
    /// version is compared: a plugin that does not load has none afkd believes.
    Restored {
        /// The version now installed.
        to: String,
    },
    /// Its source declares the installed version; nothing was touched.
    AlreadyCurrent {
        /// The version both sides agree on.
        version: String,
    },
    /// Its new version would not load the config of record, which holds one of its kinds, or
    /// adds a load error to a configuration a joined daemon runs that imports it; nothing was
    /// placed.
    Refused {
        /// The version that would have been placed.
        version: String,
        /// One sentence per holder, each naming the service that holds the kind, or the
        /// configuration that imports it.
        holders: Vec<String>,
        /// One headline per load error the new version causes, a configuration's after its name.
        problems: Vec<String>,
    },
    /// The fetch, manifest or validation failed; the plugin is as it was.
    Failed {
        /// The named fault, worded by the error that raised it.
        problem: String,
    },
}

/// One plugin's line in an [`UpdateReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginUpdate {
    /// The plugin.
    pub name: String,
    /// How it fared.
    pub outcome: UpdateOutcome,
}

/// What `afkd update` did, one entry per plugin it was asked about, in listing order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateReport {
    /// One entry per plugin, in `afkd plugins` order.
    pub plugins: Vec<PluginUpdate>,
    /// Advisory sentences for stderr, raised once for the whole sweep.
    pub warnings: Vec<String>,
}

impl UpdateReport {
    /// How many plugins ended `(advanced, already current, refused, failed)`.
    #[must_use]
    pub fn tally(&self) -> [usize; 4] {
        let mut counts = [0; 4];
        for entry in &self.plugins {
            let slot = match entry.outcome {
                UpdateOutcome::Advanced { .. } | UpdateOutcome::Restored { .. } => 0,
                UpdateOutcome::AlreadyCurrent { .. } => 1,
                UpdateOutcome::Refused { .. } => 2,
                UpdateOutcome::Failed { .. } => 3,
            };
            counts[slot] += 1;
        }
        counts
    }

    /// Whether every plugin advanced or was already current. Partial is exit 1: a script
    /// must not read "most of them worked" as success.
    #[must_use]
    pub fn ok(&self) -> bool {
        let [_, _, refused, failed] = self.tally();
        refused == 0 && failed == 0
    }
}

/// Why one of the three verbs did not do what it was asked; every variant names what it is
/// about.
#[derive(Debug, thiserror::Error)]
pub enum PluginVerbError {
    /// No anchor resolves, so the plugins root cannot be located.
    #[error(
        "{} to install a plugin into its {PLUGINS_SUBDIR_LEAF}/",
        anchor_unset(Family::Config)
    )]
    HomeUnset,
    /// A plugin of that name is already installed. Never an upgrade: it may be a live
    /// service's provider, and a silent swap would change a running daemon.
    #[error(
        "plugin `{name}` is already installed at {}; use `afkd update {name}` to advance \
         it, or `afkd uninstall {name}` first",
        path.display()
    )]
    AlreadyInstalled {
        /// The plugin.
        name: String,
        /// Where it already is.
        path: PathBuf,
    },
    /// No plugin of that name is installed.
    #[error("no plugin named `{name}` is installed{}", match hint {
        Some(nearest) => format!(" (did you mean `{nearest}`?)"),
        None => String::new(),
    })]
    NotInstalled {
        /// The name as the operator typed it.
        name: String,
        /// The nearest installed name, when one is close enough to suggest.
        hint: Option<String>,
    },
    /// The source could not be fetched, or is not one: the fetch layer's own sentence, since
    /// every caller prints it rather than matching.
    #[error("{0}")]
    Fetch(String),
    /// A bare name did not resolve through the index: carried as its own type, since its
    /// three shapes send the operator to three different places.
    #[error(transparent)]
    Index(#[from] IndexFault),
    /// The index resolved the name and that source then failed to fetch: worded so it never
    /// reads as "no such plugin".
    #[error("the index resolves `{name}` to {resolved}, which could not be fetched: {problem}")]
    IndexedSource {
        /// The name as the operator typed it.
        name: String,
        /// The source the index resolved it to (`source` is `thiserror`'s reserved name).
        resolved: String,
        /// The fetch layer's own sentence, unchanged.
        problem: String,
    },
    /// The fetched manifest is missing, unreadable or unbelievable, in `afkd plugins`' words.
    #[error("{}: {problem}", path.display())]
    Manifest {
        /// The manifest that was read.
        path: PathBuf,
        /// The one-line problem.
        problem: String,
    },
    /// A per-platform source has no archive for this host: worded apart from a broken link,
    /// since the remedy is another host or the author, not a retry.
    #[error(
        "`{plugin}` publishes no archive for {platform}, this host's platform (GET {url} \
         answered HTTP 404); nothing was placed"
    )]
    NoPlatformArchive {
        /// The plugin as the operator named it: the name, or the URL as typed.
        plugin: String,
        /// This host's platform.
        platform: String,
        /// The URL requested, the placeholder filled.
        url: String,
    },
    /// The recorded source now declares a different plugin: advancing would place a tree
    /// under a name nobody asked about, so it is refused.
    #[error(
        "its recorded source now declares plugin `{declared}`, not `{installed}`; \
         uninstall `{installed}` and install `{declared}` if that is what you meant"
    )]
    Renamed {
        /// The plugin as installed.
        installed: String,
        /// The name the fetched manifest declares now.
        declared: String,
    },
    /// A sweep met a plugin whose manifest records no source it can read: only a name the
    /// operator typed goes to the index.
    #[error(
        "its manifest records no source afkd can read, and a sweep never asks the index; run \
         `afkd update {name}` to fetch it by name through the index"
    )]
    NoRecordedSource {
        /// The plugin, as `afkd update` takes it.
        name: String,
    },
    /// The config-of-record names one of the plugin's kinds.
    #[error(
        "plugin `{plugin}` provides a kind the config still names — {}; stop the \
         service and remove the block, or edit the config, then try again",
        holders.join(", ")
    )]
    InUse {
        /// The plugin.
        plugin: String,
        /// One sentence per holder.
        holders: Vec<String>,
    },
    /// A config file still `import`s the plugin, whatever its shape, which removing would turn
    /// into an unknown-plugin fault; names each importing file and line, since afkd never edits
    /// a config.
    #[error(
        "plugin `{plugin}` is still imported by the config — {}; take the `import` out \
         first, then try again",
        imports.join(", ")
    )]
    ImportedBy {
        /// The plugin.
        plugin: String,
        /// One sentence per importing file and line.
        imports: Vec<String>,
    },
    /// A filesystem effect failed.
    #[error("{}: {source}", path.display())]
    Io {
        /// The path whose creation, rename or removal failed.
        path: PathBuf,
        /// The underlying I/O fault.
        source: io::Error,
    },
}

/// Installs the plugin at `source`, a bare name, a path, a git URL or a `.tar.gz` URL, into
/// `<config dir>/plugins`. Never an upgrade. Everything runs in staging: fetch, manifest
/// peek, recorded source and validation, and one `rename(2)` places it. Nothing is built.
/// An install for an organization's configurations carries its mark,
/// [`INSTALLED_FOR_FILENAME`], written in staging, so the plugin is never placed without it; one
/// for the operator carries none, whatever the fetched tree ships. `progress` sees each step.
///
/// # Errors
///
/// Returns a [`PluginVerbError`] when no config directory can be named, when `source` does not
/// resolve, cannot be fetched or holds no believable manifest, when the plugin is already
/// installed, when the config does not validate with it, or when a filesystem effect fails.
pub fn install_plugin(
    source: &str,
    installed_for: InstalledFor<'_>,
    progress: &dyn Fn(InstallProgress),
) -> Result<InstallReport, PluginVerbError> {
    let config_dir = config_dir().ok_or(PluginVerbError::HomeUnset)?;
    let plugins_root = config_dir.join(PLUGINS_SUBDIR_LEAF);
    // The one place a name becomes a source, before anything is created.
    let requested = Requested::from_word(source, progress)?;
    let recorded = requested.recorded.clone();

    let groups = ChildProcessGroups::new();
    let stage = StagingDir::new(&config_dir)?;
    let (root, facts) = fetch_and_peek(
        &requested.source,
        &requested.word,
        &stage,
        &groups,
        progress,
    )
    .map_err(|err| requested.blame(err))?;

    let place = install_name(&facts.name);
    let live = plugins_root.join(&place);
    // A flat `plugins/<name>/` is the same plugin; installing beside it would list it twice.
    let flat = plugins_root.join(&facts.name);
    if let Some(path) = [&live, &flat].into_iter().find(|path| path.exists()) {
        return Err(PluginVerbError::AlreadyInstalled {
            name: if path == &live { place } else { facts.name },
            path: path.clone(),
        });
    }

    let prepared = prepare(&root, &facts, &place, &recorded, installed_for, &stage)?;
    mkdir_parent(&live)?;
    rename(&prepared, &live)?;

    // Nothing is placed on `PATH`: a companion is run by the daemon, so install is never a
    // silent code-execution channel.
    Ok(InstallReport {
        name: place,
        version: facts.version,
        shape: facts.shape.to_string(),
        source: recorded,
    })
}

/// Re-fetches each installed plugin's recorded source and advances it: `name`, or every plugin
/// in listing order. Nothing aborts the list: a held plugin whose new version breaks the
/// config, loaded knowing the agent kinds `agents`, is refused and a failed one left as it was,
/// each placement atomic on its own. A plugin whose manifest does not load is restored by
/// [`restore`] instead: from the source that manifest records, or, when it records none that
/// can be read, through the index by its name, which only a `name` the operator typed reaches.
/// A sweep reports such a plugin as failed, with the hint to update it by name.
///
/// # Errors
///
/// Only no anchor or an unknown name is `Err`; an unknown name means no such directory.
pub fn update_plugins(
    name: Option<&str>,
    agents: &'static [AgentDecl],
    progress: &dyn Fn(&str, InstallProgress),
) -> Result<UpdateReport, PluginVerbError> {
    let config_dir = config_dir().ok_or(PluginVerbError::HomeUnset)?;
    let plugins_root = config_dir.join(PLUGINS_SUBDIR_LEAF);
    let placed = placed_under(&plugins_root);

    let chosen: Vec<Placed> = match name {
        Some(wanted) => vec![find_placed(&plugins_root, &placed, wanted)?],
        None => placed,
    };

    let asked = if name.is_some() {
        Asked::ByName
    } else {
        Asked::InSweep
    };
    let groups = ChildProcessGroups::new();
    let (config, warnings) = config_of_record(agents);
    let mut plugins = Vec::with_capacity(chosen.len());
    for entry in &chosen {
        let observe = |event| progress(entry.name(), event);
        let outcome = match entry {
            Placed::Loads(loaded) => advance_one(
                loaded,
                &plugins_root,
                &config_dir,
                config.as_ref(),
                agents,
                &groups,
                &observe,
            ),
            Placed::Refused(refused) => restore(
                refused,
                asked,
                &plugins_root,
                &config_dir,
                &groups,
                &observe,
            )
            .unwrap_or_else(|problem| UpdateOutcome::Failed {
                problem: problem.to_string(),
            }),
        };
        plugins.push(PluginUpdate {
            name: entry.name().to_owned(),
            outcome,
        });
    }
    Ok(UpdateReport { plugins, warnings })
}

/// A plugin directory `update` acts on: one whose manifest loads, or one whose manifest does
/// not (or is not there) and is restored rather than advanced.
#[derive(Debug, Clone)]
enum Placed {
    /// Its manifest loads; boxed, since it is the far larger of the two.
    Loads(Box<InstalledPlugin>),
    /// Its manifest is refused, or its directory holds none.
    Refused(RefusedPlugin),
}

impl Placed {
    /// The path it lives at under the plugins root.
    fn name(&self) -> &str {
        match self {
            Self::Loads(plugin) => &plugin.name,
            Self::Refused(plugin) => &plugin.name,
        }
    }

    /// Its directory, which orders the listing.
    fn dir(&self) -> &Path {
        match self {
            Self::Loads(plugin) => &plugin.dir,
            Self::Refused(plugin) => &plugin.dir,
        }
    }
}

/// Every plugin under `root`, loaded or refused, in directory order: what `afkd plugins` lists.
fn placed_under(root: &Path) -> Vec<Placed> {
    let (plugins, _) = Plugins::load_from(root);
    let mut placed: Vec<Placed> = plugins
        .installed()
        .iter()
        .cloned()
        .map(|plugin| Placed::Loads(Box::new(plugin)))
        .chain(plugins.refused().iter().cloned().map(Placed::Refused))
        .collect();
    placed.sort_by(|a, b| a.dir().cmp(b.dir()));
    placed
}

/// The plugin `name` among `placed`, exactly. Failing that, a usable name whose directory is
/// there holds a plugin discovery could not read at all, so it is restored with no source to
/// read; the same directory test as `install`'s. Otherwise the fault naming the nearest
/// spelling among both kinds.
fn find_placed(root: &Path, placed: &[Placed], name: &str) -> Result<Placed, PluginVerbError> {
    if let Some(found) = placed.iter().find(|plugin| plugin.name() == name) {
        return Ok(found.clone());
    }
    let dir = root.join(name);
    if is_plugin_name(name) && dir.is_dir() {
        return Ok(Placed::Refused(RefusedPlugin {
            name: name.to_owned(),
            dir,
            source: None,
        }));
    }
    let names: Vec<&str> = placed.iter().map(Placed::name).collect();
    Err(not_installed(name, &names))
}

/// How `update` came to a plugin whose manifest does not load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    /// The operator typed its name: `afkd update NAME`, the same act as `afkd install NAME`,
    /// so a name is all that is needed to look it up in the index.
    ByName,
    /// A bare `afkd update` walked past it. Nobody named it, so the index is never asked.
    InSweep,
}

/// Restores the plugin `refused`, whose manifest does not load, from the source that manifest
/// records or, when even that cannot be read and the operator typed its name (`asked` is
/// [`Asked::ByName`]), from that name through the index. A sweep that finds no source to read
/// fails the plugin instead. No version is compared and no holder is asked: a plugin that does
/// not load provides no kind the config of record could hold. The mark it was installed with
/// is kept, and the fetched tree is validated in staging before the directory is swapped.
fn restore(
    refused: &RefusedPlugin,
    asked: Asked,
    plugins_root: &Path,
    config_dir: &Path,
    groups: &Arc<ChildProcessGroups>,
    progress: &dyn Fn(InstallProgress),
) -> Result<UpdateOutcome, PluginVerbError> {
    let requested =
        Requested::for_refused(&refused.name, refused.source.as_deref(), asked, progress)?;
    let stage = StagingDir::new(config_dir)?;
    let (root, facts) =
        fetch_and_peek(&requested.source, &requested.word, &stage, groups, progress)
            .map_err(|err| requested.blame(err))?;

    if !same_plugin(&refused.name, &facts.name) {
        return Err(PluginVerbError::Renamed {
            installed: refused.name.clone(),
            declared: install_name(&facts.name),
        });
    }

    let organization = organization_of(&refused.dir);
    let installed_for = organization
        .as_deref()
        .map_or(InstalledFor::Operator, InstalledFor::Organization);
    let prepared = prepare(
        &root,
        &facts,
        &refused.name,
        &requested.recorded,
        installed_for,
        &stage,
    )?;
    swap_in(&plugins_root.join(&refused.name), &prepared, &stage)?;
    Ok(UpdateOutcome::Restored { to: facts.version })
}

/// Puts `prepared` in place of the plugin directory `live`, the old one parked in `stage`'s
/// trash. Old out, new in: between the two renames there is no plugin directory, never a
/// half-written one. A failed second rename puts the first back.
fn swap_in(live: &Path, prepared: &Path, stage: &StagingDir) -> Result<(), PluginVerbError> {
    let parked = stage.trash().join("replaced");
    mkdir_parent(&parked)?;
    rename(live, &parked)?;
    if let Err(err) = fs::rename(prepared, live) {
        let _ = fs::rename(&parked, live);
        return Err(PluginVerbError::Io {
            path: live.to_path_buf(),
            source: err,
        });
    }
    Ok(())
}

/// Advances one installed plugin, or say why not: the sweep's unit of work.
fn advance_one(
    entry: &InstalledPlugin,
    plugins_root: &Path,
    config_dir: &Path,
    config: Option<&afkd_lang::Config>,
    agents: &'static [AgentDecl],
    groups: &Arc<ChildProcessGroups>,
    progress: &dyn Fn(InstallProgress),
) -> UpdateOutcome {
    let holders = config_holders(&entry.name, plugins_root, config);
    match advance(
        entry,
        plugins_root,
        config_dir,
        Check::Record(holders),
        agents,
        groups,
        progress,
    ) {
        Ok(outcome) => outcome,
        Err(problem) => UpdateOutcome::Failed {
            problem: problem.to_string(),
        },
    }
}

/// Advances the installed plugin `name`, as the configurations a daemon joined to an organization
/// runs import it, from its recorded source as `afkd update <name>` does: the same fetch, the same
/// version gate and the same placement, the installed-for mark kept. Its new version is checked
/// against `configurations`, each the name and files of one that imports it, loaded knowing the
/// agent kinds `agents`, in place of the config of record: one that gains a load error refuses
/// it. Every fault is an outcome: no config directory to name, `name` not installed, and a
/// fetch, manifest or placement that fails are each [`UpdateOutcome::Failed`].
#[must_use]
pub fn update_imported(
    name: &str,
    configurations: &[(String, BTreeMap<String, String>)],
    agents: &'static [AgentDecl],
) -> UpdateOutcome {
    match config_dir() {
        Some(config_dir) => update_imported_under(name, &config_dir, configurations, agents),
        None => UpdateOutcome::Failed {
            problem: PluginVerbError::HomeUnset.to_string(),
        },
    }
}

/// [`update_imported`] under the config directory `config_dir`.
fn update_imported_under(
    name: &str,
    config_dir: &Path,
    configurations: &[(String, BTreeMap<String, String>)],
    agents: &'static [AgentDecl],
) -> UpdateOutcome {
    let plugins_root = config_dir.join(PLUGINS_SUBDIR_LEAF);
    let installed = installed_under(&plugins_root);
    // Matched as a configuration names it, so a flat `webui/` answers to `@local/webui`.
    let Some(entry) = installed
        .iter()
        .find(|plugin| install_name(&plugin.name) == name)
    else {
        return UpdateOutcome::Failed {
            problem: format!("{name} is not installed on this machine"),
        };
    };
    let outcome = advance(
        entry,
        &plugins_root,
        config_dir,
        Check::Configurations(configurations),
        agents,
        &ChildProcessGroups::new(),
        &|_| {},
    );
    outcome.unwrap_or_else(|problem| UpdateOutcome::Failed {
        problem: problem.to_string(),
    })
}

/// What a staged version is checked against before it is placed.
enum Check<'a> {
    /// The config of record, by the services holding one of the plugin's kinds, each a sentence:
    /// with any, an error the entry file raises against the staged version refuses it.
    Record(Vec<String>),
    /// The configurations a joined daemon runs that import the plugin, each its name and its
    /// files held in memory: a load error the staged version adds to any of them refuses it.
    Configurations(&'a [(String, BTreeMap<String, String>)]),
}

/// The fetch-and-swap half of [`advance_one`] and [`update_imported`]: the staged version is
/// placed once `check` passes.
fn advance(
    entry: &InstalledPlugin,
    plugins_root: &Path,
    config_dir: &Path,
    check: Check<'_>,
    agents: &'static [AgentDecl],
    groups: &Arc<ChildProcessGroups>,
    progress: &dyn Fn(InstallProgress),
) -> Result<UpdateOutcome, PluginVerbError> {
    let resolved = legacy_source(entry, PluginSource::classify(&entry.source), progress)?;
    let recorded = resolved.recorded()?;
    let stage = StagingDir::new(config_dir)?;
    let (root, facts) = fetch_and_peek(&resolved, &entry.name, &stage, groups, progress)?;

    // A source that has renamed itself is a different plugin: placing it would write under a
    // name nobody asked about. Checked before the version, so a rename is never a no-op.
    if !same_plugin(&entry.name, &facts.name) {
        return Err(PluginVerbError::Renamed {
            installed: entry.name.clone(),
            declared: install_name(&facts.name),
        });
    }

    // Decided on the declared version alone, before validation, so a no-op update costs one
    // fetch. A checkout edited without a version bump does not advance; `docs/cli.md` says so.
    if facts.version == entry.version {
        return Ok(UpdateOutcome::AlreadyCurrent {
            version: entry.version.clone(),
        });
    }

    // The new version is installed for whom the old one was.
    let organization = organization_of(&entry.dir);
    let installed_for = organization
        .as_deref()
        .map_or(InstalledFor::Operator, InstalledFor::Organization);
    let prepared = prepare(&root, &facts, &entry.name, &recorded, installed_for, &stage)?;

    // A held plugin advances only if the config still loads against what was staged, and an
    // imported one only if no configuration importing it gains a load error.
    let refused = match check {
        Check::Record(holders) if !holders.is_empty() => {
            let entry_file = config_dir.join(ENTRY_FILENAME);
            let problems = staged_load_errors(&entry_file, plugins_root, &stage.named(), agents);
            (!problems.is_empty()).then_some((holders, problems))
        }
        Check::Record(_) => None,
        Check::Configurations(configurations) => {
            added_load_errors(configurations, &entry.name, plugins_root, &stage, agents)
        }
    };
    if let Some((holders, problems)) = refused {
        return Ok(UpdateOutcome::Refused {
            version: facts.version,
            holders,
            problems,
        });
    }

    swap_in(&plugins_root.join(&entry.name), &prepared, &stage)?;

    Ok(UpdateOutcome::Advanced {
        from: entry.version.clone(),
        to: facts.version,
    })
}

/// The headline of every error the config at `entry_file` raises against the plugins under
/// `plugins_root`, each plugin under `named` standing in for its namesake. There are holders
/// only when the config of record loaded clean against the installed set, so every error here
/// is the staged version's. Faults are ignored on both sides: a broken neighbour is not this
/// verb's business, and the staged plugin has passed [`validate_staged`].
fn staged_load_errors(
    entry_file: &Path,
    plugins_root: &Path,
    named: &Path,
    agents: &'static [AgentDecl],
) -> Vec<String> {
    let trial = Plugins::load_from(plugins_root)
        .0
        .with_staged(Plugins::load_from(named).0);
    crate::configload::collecting(entry_file, &trial, agents)
        .errors
        .iter()
        .map(crate::configload::headline)
        .collect()
}

/// The configurations of `configurations`, each its name and its files held in memory, that the
/// plugin `name` staged in `stage` adds a load error to, each a sentence, and the headline of each
/// error it adds, after the configuration's name; `None` when it adds none. An error a
/// configuration raises against the plugins installed under `plugins_root` already is not the
/// staged version's, so an update meant to fix a configuration that does not load is not refused
/// for what it fixes. A file of the staged plugin is named where it is to be placed, as the
/// installed one's is.
fn added_load_errors(
    configurations: &[(String, BTreeMap<String, String>)],
    name: &str,
    plugins_root: &Path,
    stage: &StagingDir,
    agents: &'static [AgentDecl],
) -> Option<(Vec<String>, Vec<String>)> {
    let installed = Plugins::load_from(plugins_root).0;
    let trial = Plugins::load_from(plugins_root)
        .0
        .with_staged(Plugins::load_from(&stage.named()).0);
    let staged = stage.named().join(name).display().to_string();
    let placed = plugins_root.join(name).display().to_string();
    let headlines = |files: &BTreeMap<String, String>, plugins: &Plugins| -> Vec<String> {
        crate::configload::collecting_memory(files, plugins, agents)
            .errors
            .iter()
            .map(|finding| crate::configload::headline(finding).replace(&staged, &placed))
            .collect()
    };
    let mut holders = Vec::new();
    let mut problems = Vec::new();
    for (configuration, files) in configurations {
        let before = headlines(files, &installed);
        let added: Vec<String> = headlines(files, &trial)
            .into_iter()
            .filter(|headline| !before.contains(headline))
            .collect();
        if added.is_empty() {
            continue;
        }
        holders.push(format!("configuration {configuration} imports it"));
        problems.extend(
            added
                .into_iter()
                .map(|headline| format!("{configuration}: {headline}")),
        );
    }
    (!holders.is_empty()).then_some((holders, problems))
}

/// Removes the installed plugin `name`'s directory, by `rename(2)` into staging, and its state
/// directory, and nothing else. Refused while the config of record names one of its kinds, or
/// while any file of it imports the plugin, whatever its shape, naming the service or the file
/// and line; nothing is removed on a refusal. The config of record is loaded knowing the agent
/// kinds `agents`.
///
/// # Errors
///
/// Returns a [`PluginVerbError`] when no config directory can be named, when no plugin `name` is
/// installed, when the config of record still holds or imports it, or when removing its state
/// directory or its move into staging fails.
pub fn uninstall_plugin(
    name: &str,
    agents: &'static [AgentDecl],
) -> Result<UninstallReport, PluginVerbError> {
    let config_dir = config_dir().ok_or(PluginVerbError::HomeUnset)?;
    uninstall_under(name, &config_dir, installed_state_root().as_deref(), agents)
}

/// [`uninstall_plugin`] under the config directory `config_dir` and the plugins' state root
/// `state_root`, both named rather than read from the environment.
fn uninstall_under(
    name: &str,
    config_dir: &Path,
    state_root: Option<&Path>,
    agents: &'static [AgentDecl],
) -> Result<UninstallReport, PluginVerbError> {
    let plugins_root = config_dir.join(PLUGINS_SUBDIR_LEAF);
    let installed = installed_under(&plugins_root);
    let entry = find_installed(&installed, name)?.clone();

    let entry_file = config_dir.join(ENTRY_FILENAME);
    // A broken neighbour plugin is not this verb's business.
    let (plugins, _) = Plugins::load_from(&plugins_root);
    let (config, mut warnings) = config_at(&entry_file, &plugins, agents);
    let holders = config_holders(&entry.name, &plugins_root, config.as_ref());
    if !holders.is_empty() {
        return Err(PluginVerbError::InUse {
            plugin: entry.name,
            holders,
        });
    }

    // An import of a plugin that is gone fails the next load, whatever the plugin's shape.
    let imports = config_imports(&install_name(&entry.name), &entry_file, &plugins, agents);
    if !imports.is_empty() {
        return Err(PluginVerbError::ImportedBy {
            plugin: entry.name,
            imports,
        });
    }

    // The state first: a failure here leaves the plugin installed, so the verb can be run
    // again.
    warnings.extend(remove_state_dir(state_root, &entry.name)?);

    let live = plugins_root.join(&entry.name);
    let stage = StagingDir::new(config_dir)?;
    let parked = stage.trash().join(&entry.name);
    mkdir_parent(&parked)?;
    rename(&live, &parked)?;

    // A scope the last plugin just left is litter afkd made; `remove_dir` leaves a scope
    // still holding a sibling, and a failure here is ignored.
    if let Some(scope) = live
        .parent()
        .filter(|parent| *parent != plugins_root.as_path())
    {
        let _ = fs::remove_dir(scope);
    }

    // `~/.local/bin` is not looked in: afkd never writes there.
    Ok(UninstallReport {
        name: entry.name,
        warnings,
    })
}

/// Removes plugin `plugin`'s state directory under `root`, then the scope and the root it
/// leaves empty, a failure of those two ignored, as the plugins root's scope is. An absent
/// directory is nothing to do. No `root`, afkd's state directory unnamed, removes nothing and
/// says so: no child can have been started where that directory cannot be named, but another
/// environment may have made one.
///
/// # Errors
///
/// Returns [`PluginVerbError::Io`] naming the state directory when it is there and could not
/// be removed.
fn remove_state_dir(root: Option<&Path>, plugin: &str) -> Result<Vec<String>, PluginVerbError> {
    let Some(root) = root else {
        return Ok(vec![format!(
            "{}; the plugin's state directory, if it has one, is left",
            anchor_unset(Family::State)
        )]);
    };
    let dir = state_dir_under(root, plugin);
    if dir.symlink_metadata().is_ok() {
        fs::remove_dir_all(&dir).map_err(|source| PluginVerbError::Io {
            path: dir.clone(),
            source,
        })?;
    }
    if let Some(scope) = dir.parent() {
        let _ = fs::remove_dir(scope);
    }
    let _ = fs::remove_dir(root);
    Ok(Vec::new())
}

/// The plugins under `<config dir>/plugins` a daemon joined to `organization` installed for its
/// configurations, whichever process placed them, as their marks say, in listing order: the
/// root [`uninstall_plugin`] removes them from. No config directory lists none.
#[must_use]
pub fn installed_for(organization: &str) -> Vec<String> {
    config_dir().map_or_else(Vec::new, |dir| {
        marked_under(&dir.join(PLUGINS_SUBDIR_LEAF), organization)
    })
}

/// The source `update` fetches for `entry`: `recorded`, unless an older afkd installed it as
/// source from a tarball URL. Such a plugin's manifest still declares `build`, and its archive
/// may since have become one per platform at another name, so the index is asked once and its
/// answer taken only inside the recorded URL's own release directory. Anything else, the
/// index not listing the name included, keeps the recorded source, which the fetched
/// manifest's own `build` refusal then judges. A git URL or path is never looked up: the
/// index must not hand a private plugin to whoever later publishes its name.
fn legacy_source(
    entry: &InstalledPlugin,
    recorded: PluginSource,
    progress: &dyn Fn(InstallProgress),
) -> Result<PluginSource, PluginVerbError> {
    let url = match &recorded {
        PluginSource::Tarball(url) if entry.declares_build => url,
        _ => return Ok(recorded),
    };
    let index = index_url();
    progress(InstallProgress::Resolving {
        name: entry.name.clone(),
        index: index.clone(),
    });
    let listed = match resolve(&index, &entry.name) {
        Ok(listed) => listed,
        Err(IndexFault::NoSuchPlugin { .. }) => return Ok(recorded),
        Err(fault) => return Err(fault.into()),
    };
    Ok(match PluginSource::classify(&listed) {
        moved @ PluginSource::Tarball(_) if same_release_directory(url, &listed) => moved,
        _ => recorded,
    })
}

/// Whether `listed` names an asset in the same directory as `recorded`: everything up to the
/// last `/`, scheme, host and path, byte-equal. For a forge release that is the same tag of
/// the same repository, a publisher the operator already trusted, so an edited index entry
/// can rename the asset but never re-point the plugin at another host, repository or tag. A
/// `?` or `#` could fake a directory inside a query, so either refuses outright.
fn same_release_directory(recorded: &str, listed: &str) -> bool {
    if [recorded, listed]
        .iter()
        .any(|url| url.contains(['?', '#']))
    {
        return false;
    }
    match (recorded.rsplit_once('/'), listed.rsplit_once('/')) {
        (Some((ours, _)), Some((theirs, _))) => ours == theirs,
        _ => false,
    }
}

impl From<FetchFault> for PluginVerbError {
    fn from(fault: FetchFault) -> Self {
        Self::Fetch(fault.to_string())
    }
}

/// The staging tree one verb works in, `<config dir>/.plugin-staging/<pid>-<n>/`: `work/` is
/// what the fetch produces, `named/<name>/` that tree renamed so discovery can validate it
/// verbatim, `trash/` where a replaced or removed plugin is parked. [`Drop`] clears it all, a
/// panic included.
struct StagingDir {
    root: PathBuf,
}

/// Distinguishes the staging trees of one process, one per plugin in an update sweep.
static STAGE_COUNTER: AtomicUsize = AtomicUsize::new(0);

impl StagingDir {
    fn new(config_dir: &Path) -> Result<Self, PluginVerbError> {
        let root = config_dir.join(STAGING_LEAF).join(format!(
            "{}-{}",
            std::process::id(),
            STAGE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        // A tree a killed process left is cleared rather than joined.
        let _ = fs::remove_dir_all(&root);
        mkdir(&root)?;
        Ok(Self { root })
    }

    /// What the fetch writes into.
    fn work(&self) -> PathBuf {
        self.root.join("work")
    }

    /// The one-entry root the staged plugin is validated through.
    fn named(&self) -> PathBuf {
        self.root.join("named")
    }

    /// Where a replaced or removed plugin is parked until [`Drop`] takes it.
    fn trash(&self) -> PathBuf {
        self.root.join("trash")
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
        // The staging root goes too when this was its last tree; `remove_dir` spares a
        // concurrent verb's.
        if let Some(parent) = self.root.parent() {
            let _ = fs::remove_dir(parent);
        }
    }
}

/// What `afkd install` was asked for: the word, the source it means, and whether the index
/// decided that. Decided from the string and one `exists` probe, never the network, so every
/// URL and real path installs with the index down.
struct Requested {
    /// The word as typed, trimmed, for an index fault to name.
    word: String,
    /// The source the rest of the install works over.
    source: PluginSource,
    /// What goes into the placed manifest: for a name, the resolved URL, so `update` never
    /// needs the index.
    recorded: String,
    /// Whether [`Self::source`] came from the index rather than from the operator.
    via_index: bool,
}

impl Requested {
    /// Decides what `word` names. `progress` hears `Resolving` only if the index is asked.
    fn from_word(word: &str, progress: &dyn Fn(InstallProgress)) -> Result<Self, PluginVerbError> {
        let word = word.trim();
        let direct = PluginSource::classify(word);
        // `recorded` is the whole probe: `Ok` is a URL, or a path that is really there.
        match direct.recorded() {
            // Used as typed, with no request made.
            Ok(recorded) => Ok(Self {
                word: word.to_owned(),
                source: direct,
                recorded,
                via_index: false,
            }),
            // Only a bare name goes to the index; a mistyped path keeps the path fault.
            Err(fault) if !is_name(word) => Err(fault.into()),
            Err(_) => Self::through_the_index(word, progress),
        }
    }

    /// Resolves a bare `name` through the published index.
    fn through_the_index(
        name: &str,
        progress: &dyn Fn(InstallProgress),
    ) -> Result<Self, PluginVerbError> {
        let index = index_url();
        progress(InstallProgress::Resolving {
            name: name.to_owned(),
            index: index.clone(),
        });
        let source = PluginSource::classify(&resolve(&index, name)?);
        // The index refuses a non-URL source, but this goes through the same door.
        let recorded = source.recorded()?;
        Ok(Self {
            word: name.to_owned(),
            source,
            recorded,
            via_index: true,
        })
    }

    /// What restoring the plugin `name` fetches: `recorded`, the source its manifest names, as
    /// `update` would take it, or with none, `name` through the index when the operator typed
    /// it (`asked` is [`Asked::ByName`]). With none in a sweep it is
    /// [`PluginVerbError::NoRecordedSource`], before any index call.
    fn for_refused(
        name: &str,
        recorded: Option<&str>,
        asked: Asked,
        progress: &dyn Fn(InstallProgress),
    ) -> Result<Self, PluginVerbError> {
        let Some(recorded) = recorded else {
            return match asked {
                Asked::ByName => Self::through_the_index(name, progress),
                Asked::InSweep => Err(PluginVerbError::NoRecordedSource {
                    name: name.to_owned(),
                }),
            };
        };
        let source = PluginSource::classify(recorded);
        let recorded = source.recorded()?;
        Ok(Self {
            word: name.to_owned(),
            source,
            recorded,
            via_index: false,
        })
    }

    /// Re-words a fetch failure when the index chose the source, so a listed name whose host
    /// is down never reads as "no such plugin". Other faults already say so themselves.
    fn blame(&self, err: PluginVerbError) -> PluginVerbError {
        match err {
            PluginVerbError::Fetch(problem) if self.via_index => PluginVerbError::IndexedSource {
                name: self.word.clone(),
                resolved: self.recorded.clone(),
                problem,
            },
            other => other,
        }
    }
}

/// Fetches `source` into staging and reads its manifest: early and cheap, so an already
/// installed plugin is refused before any swap. `asked_for` is the plugin as the operator
/// named it, for a fault that has no manifest to read a name from.
fn fetch_and_peek(
    source: &PluginSource,
    asked_for: &str,
    stage: &StagingDir,
    groups: &Arc<ChildProcessGroups>,
    progress: &dyn Fn(InstallProgress),
) -> Result<(PathBuf, ManifestFacts), PluginVerbError> {
    let work = stage.work();
    mkdir(&work)?;
    // Honour the operator's `*_PROXY` and `NO_PROXY`.
    let proxy = ureq::Proxy::try_from_env();
    let root = fetch_into(source, &work, groups, proxy, progress).map_err(|fault| match fault {
        FetchFault::NoPlatformArchive { url, platform } => PluginVerbError::NoPlatformArchive {
            plugin: asked_for.to_owned(),
            platform,
            url,
        },
        other => other.into(),
    })?;
    let manifest_path = root.join(MANIFEST_FILENAME);
    if !manifest_path.is_file() {
        return Err(PluginVerbError::Manifest {
            path: manifest_path,
            problem: "the fetched tree holds no plugin manifest at its root".to_owned(),
        });
    }
    let facts = manifest_facts(&manifest_path).map_err(|problem| PluginVerbError::Manifest {
        path: manifest_path,
        problem,
    })?;
    Ok((root, facts))
}

/// Names the staged tree `place`, records its source, marks whom it is installed for and
/// validates it. The tree is placed as it arrived: nothing in it is run or compiled on this
/// host.
fn prepare(
    root: &Path,
    facts: &ManifestFacts,
    place: &str,
    recorded: &str,
    installed_for: InstalledFor<'_>,
    stage: &StagingDir,
) -> Result<PathBuf, PluginVerbError> {
    let named = stage.named();
    let staged = named.join(place);
    mkdir_parent(&staged)?;
    rename(root, &staged)?;

    record_source(&staged.join(MANIFEST_FILENAME), facts, recorded)?;
    mark(&staged, installed_for)?;
    validate_staged(&named, &staged, facts)?;
    Ok(staged)
}

/// Writes the staged plugin at `staged`'s mark for `installed_for`. A mark the fetched tree
/// ships is removed first, a symlink as itself, so the operator's plugin never reads as an
/// organization's and the mark is never written through a link.
fn mark(staged: &Path, installed_for: InstalledFor<'_>) -> Result<(), PluginVerbError> {
    let path = staged.join(INSTALLED_FOR_FILENAME);
    let fault = |source| PluginVerbError::Io {
        path: path.clone(),
        source,
    };
    match fs::remove_file(&path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(fault(err)),
        _ => {}
    }
    if let InstalledFor::Organization(organization) = installed_for {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(fault)?;
        writeln!(file, "{organization}").map_err(fault)?;
    }
    Ok(())
}

/// The organization a daemon joined to it installed the plugin placed at `dir` for, as its
/// mark says; `None` for one the operator installed. Only a regular file is read, never a link.
fn organization_of(dir: &Path) -> Option<String> {
    let path = dir.join(INSTALLED_FOR_FILENAME);
    if !fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let text = fs::read_to_string(&path).ok()?;
    let organization = text.trim_end();
    (!organization.is_empty()).then(|| organization.to_owned())
}

/// [`installed_for`] over the plugins root `root`.
fn marked_under(root: &Path, organization: &str) -> Vec<String> {
    installed_under(root)
        .into_iter()
        .filter(|plugin| organization_of(&plugin.dir).as_deref() == Some(organization))
        .map(|plugin| plugin.name)
        .collect()
}

/// Holds the staged plugin to discovery's own [`Plugins::load_from`](crate::plugins::Plugins):
/// a manifest that installs is one that resolves, because the same code said so.
fn validate_staged(
    named: &Path,
    staged: &Path,
    facts: &ManifestFacts,
) -> Result<(), PluginVerbError> {
    let manifest_path = staged.join(MANIFEST_FILENAME);
    // Discovery tolerates an `exec` that climbs out of the plugin, since it runs nothing; but
    // install places the tree, and such an `exec` names a file the plugin does not own and
    // `uninstall` would not remove.
    if let Some(exec) = &facts.exec {
        let target = lexically_normal(&staged.join(exec));
        if !target.starts_with(lexically_normal(staged)) {
            return Err(PluginVerbError::Manifest {
                path: manifest_path,
                problem: format!(
                    "declares exec `{exec}`, which resolves outside the plugin's own \
                     directory; `exec` is relative to it"
                ),
            });
        }
    }
    let (staged_plugins, faults) = Plugins::load_from(named);
    if let Some(fault) = faults.into_iter().next() {
        return Err(match fault {
            afkd_lang::ConfigError::PluginManifest { path, problem } => {
                PluginVerbError::Manifest { path, problem }
            }
            other => PluginVerbError::Manifest {
                path: manifest_path,
                problem: other.to_string(),
            },
        });
    }
    if staged_plugins.installed().len() != 1 {
        return Err(PluginVerbError::Manifest {
            path: manifest_path,
            problem: "the fetched tree did not resolve to exactly one plugin".to_owned(),
        });
    }
    Ok(())
}

/// Rewrites the staged manifest's `source` value, those bytes and no others, to the resolved
/// source. A splice: `toml` here has no writer, and a round-trip would lose comments, key
/// order and unknown fields.
fn record_source(
    manifest_path: &Path,
    facts: &ManifestFacts,
    recorded: &str,
) -> Result<(), PluginVerbError> {
    let text = read(manifest_path)?;
    let span = facts.source_span.clone();
    // A mismatch would mean the staging tree changed under us.
    if span.end > text.len() || !text.is_char_boundary(span.start) {
        return Err(PluginVerbError::Manifest {
            path: manifest_path.to_path_buf(),
            problem: "its `source` could not be rewritten: the file changed while it was \
                      being read"
                .to_owned(),
        });
    }
    let mut out = String::with_capacity(text.len() + recorded.len());
    out.push_str(&text[..span.start]);
    out.push_str(&toml_quoted(recorded));
    out.push_str(&text[span.end..]);
    write(manifest_path, &out)
}

/// `value` as a TOML basic string, quotes and all: a manifest afkd cannot re-read would be the
/// worst possible bug here.
fn toml_quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Why a bounded child did not come back with an exit status.
pub(crate) enum Bounded {
    /// The spawn failed: the program is absent or not executable.
    SpawnFailed(String),
    /// It outlived its budget, and its process group was ended.
    TimedOut,
}

/// Spawns `spec` through the chokepoint and waits at most `budget`, ending the whole group on
/// expiry: the clone's bound. On expiry the group is killed outright, not laddered: a clone
/// that has already outlived its budget is handed no grace on top.
pub(crate) fn wait_bounded(
    groups: &Arc<ChildProcessGroups>,
    token: &str,
    spec: &SpawnSpec,
    budget: Duration,
) -> Result<Output, Bounded> {
    let (child, pgid) = groups
        .spawn_in_group(token, spec, &SandboxStack::default())
        .map_err(|err| Bounded::SpawnFailed(err.to_string()))?;
    let (tx, rx) = mpsc::channel();
    let reaper = thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let result = match rx.recv_timeout(budget) {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(err)) => Err(Bounded::SpawnFailed(err.to_string())),
        Err(_) => {
            groups.kill_group_now(token);
            Err(Bounded::TimedOut)
        }
    };
    let _ = reaper.join();
    groups.deregister(pgid);
    result
}

/// Folds `.` and `..` out of a path without touching the filesystem.
fn lexically_normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The config `update` and `uninstall` check a kind against: the config of record. No daemon
/// is asked: a running daemon never rescans, so what matters is the config next loaded. An
/// absent config is no holders; one that does not load warns, and the verb proceeds, since a
/// refusal from an unreadable config would be unfalsifiable. It is loaded knowing the agent
/// kinds `agents`.
#[must_use]
pub fn config_of_record(agents: &'static [AgentDecl]) -> (Option<afkd_lang::Config>, Vec<String>) {
    match afkd_wire::paths::default_config_path() {
        // A broken neighbour plugin is not this verb's business.
        Ok(path) => config_at(&path, &PluginsRoot::installed().discover().0, agents),
        Err(_) => (None, Vec::new()),
    }
}

/// [`config_of_record`] over an explicit path, for the tests.
fn config_at(
    path: &Path,
    plugins: &Plugins,
    agents: &'static [AgentDecl],
) -> (Option<afkd_lang::Config>, Vec<String>) {
    if !path.is_file() {
        return (None, Vec::new());
    }
    match crate::configload::strict(path, plugins, agents) {
        Ok(config) => (Some(config), Vec::new()),
        Err(err) => (
            None,
            vec![format!(
                "{} could not be read, so afkd could not check whether a service still \
                 names one of this plugin's kinds: {err}",
                path.display()
            )],
        ),
    }
}

/// One service that holds a plugin-provided kind, and how it reaches it.
struct Holder {
    service: String,
    role: &'static str,
    kind: String,
    /// The agent carrying a worker kind; `None` for a trigger.
    via: Option<String>,
}

impl Holder {
    /// The refusal's sentence: the kind, the service, and for a worker the agent, the block to
    /// edit.
    fn sentence(&self) -> String {
        match &self.via {
            Some(agent) => format!(
                "{} {} is held by service {} (agent {agent})",
                self.role, self.kind, self.service
            ),
            None => format!(
                "{} {} is held by service {}",
                self.role, self.kind, self.service
            ),
        }
    }
}

/// Every sentence naming a service holding one of `plugin`'s kinds: each looked up as the
/// build looks it up, by structure, not display strings. A worker kind's agent is found
/// through the reload's reachability walk, so one reached only through a nested proc counts.
fn config_holders(
    plugin: &str,
    plugins_root: &Path,
    config: Option<&afkd_lang::Config>,
) -> Vec<String> {
    let Some(config) = config else {
        return Vec::new();
    };
    let (plugins, _) = Plugins::load_from(plugins_root);
    let workers: Vec<(&str, &str)> = config
        .agents
        .iter()
        .filter_map(|agent| {
            let decl = plugins
                .worker(&agent.worker_kind)
                .filter(|decl| decl.plugin == plugin)?;
            Some((agent.name.as_str(), decl.kind.as_str()))
        })
        .collect();

    let mut holders: Vec<Holder> = Vec::new();
    for service in &config.services {
        if let Some(decl) = plugins
            .trigger(&service.trigger.kind)
            .filter(|decl| decl.plugin == plugin)
        {
            holders.push(Holder {
                service: service.name.clone(),
                role: "trigger",
                kind: decl.kind.clone(),
                via: None,
            });
        }
        if workers.is_empty() {
            continue;
        }
        let mut refs = ReachableRefs::default();
        let mut seen = Vec::new();
        for body in service.bodies() {
            collect_reachable_refs(body, Within::service(config, service), &mut refs, &mut seen);
        }
        for name in &refs.agents {
            if let Some((agent, kind)) = workers.iter().find(|(agent, _)| agent == name) {
                holders.push(Holder {
                    service: service.name.clone(),
                    role: "worker",
                    kind: kind.to_string(),
                    via: Some(agent.to_string()),
                });
            }
        }
    }
    holders.iter().map(Holder::sentence).collect()
}

/// Every sentence naming a loaded file that imports the plugin `plugin`. The load's errors
/// are ignored, so an unrelated break cannot silently swallow the refusal.
fn config_imports(
    plugin: &str,
    config_path: &Path,
    plugins: &Plugins,
    agents: &'static [AgentDecl],
) -> Vec<String> {
    if !config_path.is_file() {
        return Vec::new();
    }
    let outcome = crate::configload::collecting(config_path, plugins, agents);
    outcome
        .imports
        .iter()
        .filter(|edge| edge.plugin == plugin)
        .map(|edge| {
            format!(
                "`{}:{}` imports `{}`",
                edge.file.display(),
                edge.line,
                edge.plugin
            )
        })
        .collect()
}

/// The plugins installed under `root`, faults and all: a broken sibling must not block
/// uninstalling a good plugin.
fn installed_under(root: &Path) -> Vec<InstalledPlugin> {
    Plugins::load_from(root).0.installed().to_vec()
}

/// The installed plugin `name`, or the fault naming the nearest spelling; a bare `inbox`
/// finds `@local/inbox`.
fn find_installed<'a>(
    installed: &'a [InstalledPlugin],
    name: &str,
) -> Result<&'a InstalledPlugin, PluginVerbError> {
    installed
        .iter()
        .find(|plugin| plugin.name == name)
        .ok_or_else(|| {
            let names: Vec<&str> = installed.iter().map(|p| p.name.as_str()).collect();
            not_installed(name, &names)
        })
}

/// The fault for `name` among the installed `names`, with the nearest spelling when one is
/// close enough to suggest.
fn not_installed(name: &str, names: &[&str]) -> PluginVerbError {
    let local = install_name(name);
    PluginVerbError::NotInstalled {
        name: name.to_owned(),
        hint: if names.contains(&local.as_str()) {
            Some(local)
        } else {
            nearest_keyword(name, names).map(str::to_owned)
        },
    }
}

/// `create_dir_all`, with the offending path in the fault.
fn mkdir(path: &Path) -> Result<(), PluginVerbError> {
    fs::create_dir_all(path).map_err(|source| PluginVerbError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// `create_dir_all` over `path`'s parent: for `@scope/leaf` the scope nobody else creates.
/// The fallback is unreachable, since every name holds a non-empty segment.
fn mkdir_parent(path: &Path) -> Result<(), PluginVerbError> {
    mkdir(path.parent().unwrap_or(path))
}

/// `rename`, with the path in the fault: the one place atomicity lives.
fn rename(from: &Path, to: &Path) -> Result<(), PluginVerbError> {
    fs::rename(from, to).map_err(|source| PluginVerbError::Io {
        path: to.to_path_buf(),
        source,
    })
}

/// `read_to_string`, with the offending path in the fault.
fn read(path: &Path) -> Result<String, PluginVerbError> {
    fs::read_to_string(path).map_err(|source| PluginVerbError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// `write`, with the offending path in the fault.
fn write(path: &Path, body: &str) -> Result<(), PluginVerbError> {
    fs::write(path, body).map_err(|source| PluginVerbError::Io {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_lang::PluginShape;
    use std::os::unix::fs::PermissionsExt;

    /// A realistic provider manifest, written the way a real out-of-tree plugin ships one:
    /// comments, a key order nothing sorts, an unknown top-level field the schema
    /// deliberately tolerates, a duration-typed setting, and a worker kind beside the
    /// trigger. `build` and `shape` are parameters because the cases below turn exactly
    /// those two.
    fn linear_manifest(version: &str, build: Option<&str>, shape: &str) -> String {
        format!(
            r#"# afkd-linear — the Linear board as a trigger.
name = "linear"
version = "{version}"
proto = 2
shape = "{shape}"
# Rewritten by `afkd install` to whatever it actually resolved:
source = "https://github.com/example/afkd-linear"
exec = "afkd-linear"
{build_line}
# A field this afkd does not know. Tolerated on purpose (ADR-0082 §6).
homepage = "https://example.com/afkd-linear"

[[kind]]
role = "trigger"
name = "linear"
main = true

  [[kind.setting]]
  type = "str"
  name = "api_key"
  required = true

  [[kind.setting]]
  name = "team"
  required = true
  type = "str"

  [[kind.setting]]
  name = "every"
  type = "duration"

  [[kind.setting]]
  name = "label"
  type = "list[str]"

  [[kind.slot]]
  name = "on_run"
  param = [ {{ name = "run", type = "afkd.Run" }} ]

[[kind]]
name = "bot"
role = "worker"

  [[kind.setting]]
  name = "model"
  type = "str"
"#,
            build_line = match build {
                Some(line) => format!("build = \"{line}\"\n"),
                None => String::new(),
            }
        )
    }

    /// Plants a plugin source tree at `<root>/<dir>`: a manifest and a `+x` `exec`, which is
    /// what a scripting plugin's whole checkout looks like.
    fn plant_source(root: &Path, dir: &str, manifest: &str) -> PathBuf {
        let home = root.join(dir);
        fs::create_dir_all(&home).expect("mk source");
        fs::write(home.join(MANIFEST_FILENAME), manifest).expect("write manifest");
        let exec = home.join("afkd-linear");
        fs::write(&exec, "#!/bin/sh\nexec cat\n").expect("write exec");
        fs::set_permissions(&exec, fs::Permissions::from_mode(0o755)).expect("+x");
        home
    }

    /// Drives the whole staged half of an install over a local fixture — fetches, peeks,
    /// prepares — and reports the staging root so a test can assert it was cleared.
    ///
    /// No environment is touched: every anchor is a path this fixture owns, which is what
    /// keeps these runnable beside the rest of the crate's parallel tests.
    fn prepare_fixture(
        work_root: &Path,
        fixture: &Path,
        installed_for: InstalledFor<'_>,
    ) -> (StagingDir, Result<PathBuf, PluginVerbError>) {
        let config_dir = work_root.join("config");
        let groups = ChildProcessGroups::new();
        let stage = StagingDir::new(&config_dir).expect("staging dir");
        let source = PluginSource::Path(fixture.to_path_buf());
        let out = (|| {
            let recorded = source.recorded()?;
            let (tree, facts) = fetch_and_peek(&source, "linear", &stage, &groups, &|_| {})?;
            prepare(
                &tree,
                &facts,
                &install_name(&facts.name),
                &recorded,
                installed_for,
                &stage,
            )
        })();
        // The staging dir is handed BACK rather than dropped here: a successful prepare
        // lives inside it, and dropping it would delete the very tree under assertion.
        (stage, out)
    }

    /// Drops `stage` and reports the root it cleared, so an assertion about the clearance
    /// reads as one line.
    fn cleared(stage: StagingDir) -> PathBuf {
        let root = stage.root.clone();
        drop(stage);
        root
    }

    #[test]
    fn the_source_splice_preserves_comments_unknown_fields_and_key_order() {
        // The realistic-input rule: the manifest carries a comment above the spliced key,
        // an unknown top-level field, a `[[kind]]` table after it, and a multi-byte
        // value — every one of which a serde round-trip through a writer would lose.
        let root = tempfile::tempdir().expect("tempdir");
        let manifest = "# afkd-linear\n\
                        name = \"linear\"\n\
                        # a comment directly above the spliced key\n\
                        source = \"https://github.com/example/afkd-linear\"\n\
                        version = \"0.3.1\"\n\
                        proto = 2\n\
                        shape = \"provider\"\n\
                        exec = \"afkd-linear\"\n\
                        description = \"リニアの板を読む\"\n\
                        \n\
                        [[kind]]\n\
                        name = \"linear\"\n\
                        role = \"trigger\"\n\
                        slot = [ { name = \"on_run\", param = [ { name = \"run\", type = \"afkd.Run\" } ] } ]\n";
        // Under a directory named for the plugin, so the re-read below can go through
        // discovery's own loader rather than a second parser.
        let home = root.path().join("linear");
        fs::create_dir_all(&home).expect("mk");
        let path = home.join(MANIFEST_FILENAME);
        fs::write(&path, manifest).expect("write");
        let facts = manifest_facts(&path).expect("peek");

        // A path that needs escaping: a quote and a backslash, which a naive splice would
        // write straight through and make the manifest unreadable.
        let recorded = "/srv/plug\"ins\\linear";
        record_source(&path, &facts, recorded).expect("splice");
        let after = fs::read_to_string(&path).expect("re-read");

        assert_eq!(
            after,
            manifest.replace(
                "\"https://github.com/example/afkd-linear\"",
                "\"/srv/plug\\\"ins\\\\linear\""
            ),
            "only the `source` value's bytes changed"
        );
        // …and afkd can still read what afkd wrote, with the escapes decoded.
        let again = manifest_facts(&path).expect("re-peek");
        assert_eq!(again.name, "linear");
        assert!(
            after.contains("リニアの板を読む"),
            "the multi-byte value survives"
        );
        assert_eq!(
            placed_source(&path),
            recorded,
            "the escaped value decodes back to exactly what was recorded"
        );
    }

    /// The `source` a manifest carries as **discovery** reads it — the honest way to assert
    /// what a splice *means* rather than what bytes it spelled, since only the real loader
    /// decodes the TOML escapes.
    fn placed_source(manifest_path: &Path) -> String {
        let root = manifest_path
            .parent()
            .and_then(Path::parent)
            .expect("the manifest sits under <root>/<name>/");
        let (plugins, faults) = Plugins::load_from(root);
        assert!(faults.is_empty(), "{faults:?}");
        plugins
            .installed()
            .first()
            .expect("one plugin")
            .source
            .clone()
    }

    #[test]
    fn every_install_refusal_clears_the_stage() {
        // Each path by which an install refuses a manifest names the problem as a manifest
        // refusal, clears its staging tree and places nothing. TOML that does not parse; a
        // protocol this build does not speak, proto 1 (the untyped `[[trigger]]` list with its
        // nested `[[trigger.block]]` vocabulary) and a newer one alike, both integers named;
        // typed tables the manifest reader refuses, a `[[value]]`, a setting typed `string` or
        // `List` and a `returns` naming a list of an undeclared type (its other refusals are
        // `manifest_v2`'s rows); an `exec` that climbs out of the plugin's directory, which
        // discovery tolerates because it never runs anything, but install *places* the tree
        // and the daemon would then run a file the plugin does not own; a name that becomes a
        // path escape under the plugins root; and a manifest still declaring `build`, whose
        // line must never run here (its `touch` would leave the marker).
        let proto_1 = "# afkd-linear, before manifest v2.\n\
                       name = \"linear\"\nversion = \"0.2.0\"\nproto = 1\nshape = \"provider\"\n\
                       source = \"https://github.com/example/afkd-linear\"\n\
                       exec = \"afkd-linear\"\n\
                       \n[[trigger]]\nkind = \"linear\"\n\
                       settings = [\"api_key\", \"team\", \"on_done\"]\n\
                       required = [\"api_key\", \"team\"]\n\
                       \n[[trigger.block]]\npath = \"on_done\"\n\
                       settings = [\"add_label\", \"comment\"]\nrepeatable = [\"add_label\"]\n";
        let linear = || linear_manifest("0.3.1", None, "provider");
        let marker = tempfile::tempdir().expect("marker dir");
        let ran = marker.path().join("the build ran");
        let protocol = |proto: u32| {
            format!("declares plugin protocol {proto}; this afkd requires manifest v2 (proto = 2)")
        };
        let mut rows: Vec<(&str, String, String)> = vec![
            (
                "unparsable",
                "name = \"linear\"\nversion = 0.3.1\nproto = 2\n".into(),
                "TOML parse error".into(),
            ),
            ("proto 1", proto_1.into(), protocol(1)),
            (
                "proto 3",
                linear().replace("proto = 2", "proto = 3"),
                protocol(3),
            ),
            (
                "a value table",
                crate::testutil::manifest_v2::kanban_fixture("@acme/kanban")
                    + &values(&["me", "bot_ボット"]),
                "declares `[[value]]` `me`, `bot_ボット`, but plugins expose no values; give \
                 \"myself\" as an action parameter's `default`, or as an action that takes no \
                 argument"
                    .into(),
            ),
            (
                "a setting typed string",
                linear().replacen(
                    "  name = \"team\"\n  required = true\n  type = \"str\"",
                    "  name = \"team\"\n  required = true\n  type = \"string\"",
                    1,
                ),
                "declares setting `team` on kind `linear` with type `string`; a type is int, \
                 float, bool, str, duration, enum, list[T], map[str, T] or T?; write `str`"
                    .into(),
            ),
            (
                "a setting typed List[str]",
                linear().replacen(
                    "  name = \"label\"\n  type = \"list[str]\"",
                    "  name = \"label\"\n  type = \"List[str]\"",
                    1,
                ),
                "declares setting `label` on kind `linear` with type `List[str]`; a type is int, \
                 float, bool, str, duration, enum, list[T], map[str, T] or T?; write `list[str]`"
                    .into(),
            ),
            (
                "a returns naming a list of a type that is not one",
                crate::testutil::manifest_v2::kanban_fixture("@acme/kanban").replacen(
                    "[[action]]\nname = \"move_to\"\n",
                    "[[action]]\nname = \"move_to\"\nreturns = \"list[Crad]\"\n",
                    1,
                ),
                "declares action `move_to` returning type `list[Crad]`; a type is int, float, \
                 bool, str, duration, time, list[T], map[str, T], T? or a handle type it declares \
                 (Card, Pull_Request)"
                    .into(),
            ),
            (
                "a path-escaping name",
                linear().replacen("name = \"linear\"", "name = \"../escape\"", 1),
                "cannot be a plugin's path under the plugins root".into(),
            ),
            (
                "a manifest declaring build",
                linear_manifest(
                    "0.3.1",
                    Some(&format!("touch '{}'", ran.display())),
                    "provider",
                ),
                "declares `build`, but afkd never builds a plugin: publish the finished tree, \
                 holding only what it runs, and drop the line"
                    .into(),
            ),
        ];
        for escape in ["../../../usr/bin/id", "/usr/bin/id", "nested/../../escape"] {
            rows.push((
                escape,
                linear().replace("exec = \"afkd-linear\"", &format!("exec = \"{escape}\"")),
                format!(
                    "declares exec `{escape}`, which resolves outside the plugin's own \
                     directory; `exec` is relative to it"
                ),
            ));
        }
        for (i, (label, manifest, needle)) in rows.into_iter().enumerate() {
            let root = tempfile::tempdir().expect("tempdir");
            let fixture = plant_source(root.path(), &format!("checkout{i}"), &manifest);
            let plugins_root = root.path().join("config").join("plugins");
            let (stage, out) = prepare_fixture(root.path(), &fixture, InstalledFor::Operator);
            let fault = out.expect_err(&format!("{label} must be refused"));
            assert!(fault.to_string().contains(&needle), "{label}: {fault}");
            assert!(
                matches!(&fault, PluginVerbError::Manifest { problem, .. } if problem.contains(&needle)),
                "{label}: a manifest refusal, got {fault:?}"
            );
            assert!(!cleared(stage).exists(), "{label}: staging is cleared");
            assert!(!plugins_root.exists(), "{label}: nothing is placed");
        }
        assert!(!ran.exists(), "a declared build never runs");

        // The negative control: an `exec` one directory DOWN is ordinary and installs.
        let root = tempfile::tempdir().expect("tempdir");
        let fixture = plant_source(
            root.path(),
            "nested",
            &linear().replace("exec = \"afkd-linear\"", "exec = \"bin/afkd-linear\""),
        );
        let (stage, out) = prepare_fixture(root.path(), &fixture, InstalledFor::Operator);
        out.expect("a nested exec is fine");
        drop(stage);
    }

    #[test]
    fn a_plugin_installed_for_an_organization_is_marked_and_one_for_the_operator_never_is() {
        // An organization's install writes its mark in staging, before the plugin is placed; the
        // operator's carries none. A mark the fetched tree ships is believed by neither.
        for (installed_for, ships, want) in [
            (InstalledFor::Organization("acme"), None, Some("acme")),
            (InstalledFor::Operator, Some("acme\n"), None),
            (
                InstalledFor::Organization("zz99"),
                Some("acme\n"),
                Some("zz99"),
            ),
        ] {
            let root = tempfile::tempdir().expect("tempdir");
            let fixture = plant_source(
                root.path(),
                "checkout",
                &linear_manifest("0.3.1", None, "provider"),
            );
            if let Some(text) = ships {
                fs::write(fixture.join(INSTALLED_FOR_FILENAME), text).expect("ship a mark");
            }
            let (stage, out) = prepare_fixture(root.path(), &fixture, installed_for);
            let staged = out.expect("a plain provider stages");
            let path = staged.join(INSTALLED_FOR_FILENAME);
            match want {
                Some(organization) => {
                    let meta = fs::symlink_metadata(&path).expect("marked");
                    assert!(meta.is_file(), "{installed_for:?}: a regular file");
                    assert_eq!(
                        fs::read_to_string(&path).expect("read the mark"),
                        format!("{organization}\n"),
                        "{installed_for:?}"
                    );
                }
                None => assert!(!path.exists(), "{installed_for:?}: no mark is left"),
            }
            assert_eq!(
                organization_of(&staged).as_deref(),
                want,
                "{installed_for:?}"
            );
            drop(stage);
        }
    }

    #[test]
    fn a_mark_is_never_written_through_a_symlink_nor_read_through_one() {
        // A git clone or a tarball can ship the mark as a link, which a path source's copy
        // follows, so the link is planted straight into a tree standing in for the staged one.
        let root = tempfile::tempdir().expect("tempdir");
        let staged = root.path().join("staged");
        fs::create_dir_all(&staged).expect("mk staged");
        let target = root.path().join("elsewhere");
        fs::write(&target, "untouched\n").expect("write the target");
        let path = staged.join(INSTALLED_FOR_FILENAME);
        let plant = || std::os::unix::fs::symlink(&target, &path).expect("plant the link");
        let untouched = || {
            assert_eq!(
                fs::read_to_string(&target).expect("read the target"),
                "untouched\n",
                "nothing is written through the link"
            );
        };

        plant();
        assert_eq!(organization_of(&staged), None, "a link is not read");
        mark(&staged, InstalledFor::Operator).expect("the operator's install");
        assert_eq!(
            fs::symlink_metadata(&path).err().map(|err| err.kind()),
            Some(io::ErrorKind::NotFound),
            "the link is removed"
        );
        untouched();

        plant();
        mark(&staged, InstalledFor::Organization("acme")).expect("an organization's install");
        let meta = fs::symlink_metadata(&path).expect("marked");
        assert!(meta.is_file(), "a regular file, not a link: {meta:?}");
        assert_eq!(fs::read_to_string(&path).expect("read the mark"), "acme\n");
        assert_eq!(organization_of(&staged).as_deref(), Some("acme"));
        untouched();
    }

    #[test]
    fn marked_under_lists_only_the_plugins_marked_for_the_organization() {
        let names = ["@acme/kanban", "@other/kanban", "@local/kanban"];
        let root = tempfile::tempdir().expect("tempdir");
        for name in names {
            let dir = root.path().join(name);
            fs::create_dir_all(&dir).expect("mk plugin dir");
            fs::write(
                dir.join(MANIFEST_FILENAME),
                crate::testutil::manifest_v2::kanban_fixture(name),
            )
            .expect("write the manifest");
        }
        assert_eq!(installed_under(root.path()).len(), 3, "all three load");
        for (name, organization) in [(names[0], "acme\n"), (names[1], "zz99\n")] {
            let mark = root.path().join(name).join(INSTALLED_FOR_FILENAME);
            fs::write(mark, organization).expect("mark the plugin");
        }

        assert_eq!(marked_under(root.path(), "acme"), ["@acme/kanban"]);
        assert_eq!(marked_under(root.path(), "zz99"), ["@other/kanban"]);
        assert!(
            marked_under(root.path(), "nobody").is_empty(),
            "the unmarked plugin is no organization's"
        );
    }

    /// Writes every `(relative path, body)` in `files` under a fresh root that doubles as
    /// the config directory, and the plugins discovery loads under its `plugins/` — the
    /// path `config_of_record` takes on a real host.
    fn v2_tree(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf, Plugins) {
        let root = tempfile::tempdir().expect("tempdir");
        for (rel, body) in files {
            let path = root.path().join(rel);
            fs::create_dir_all(path.parent().expect("has parent")).expect("mk dir");
            fs::write(&path, body).expect("write a tree file");
        }
        let plugins_root = root.path().join(PLUGINS_SUBDIR_LEAF);
        let (plugins, faults) = Plugins::load_from(&plugins_root);
        assert!(faults.is_empty(), "{faults:?}");
        let entry = root.path().join("daemon.afk");
        (root, entry, plugins)
    }

    /// A v2 config that holds `@acme/kanban` twice over: `cards` runs on its main trigger
    /// kind, and reaches an agent on its worker kind only through a proc its slot calls.
    /// Beside it, `quiet` sends to a `claude` agent and holds nothing — the control.
    const KANBAN_HOLDING_CONFIG: &str = r#"import "afkd"; import "svc:manual"; import "ai:claude"

import "@acme/kanban"

fast :: agent(kanban.fast) {
  timeout 30m
  tier    Large
}

scribe :: agent(claude) {
  timeout 5m
  model   "haiku"
}

deep :: proc(run: afkd.Run) {
  _ = ask fast("groom the board — 看板を整理して")
}

cards :: service(kanban) {
  board "https://kanban.example/b/42/看板"
  jail  unconfined

  on_run proc(run: afkd.Run, card: kanban.Card) {
    deep(run)
  }
}

quiet :: service(manual) {
  jail unconfined
  on_run proc(run: afkd.Run) {
    _ = ask scribe("記録: note it")
  }
}
"#;

    /// [`KANBAN_HOLDING_CONFIG`]'s control alone: nothing on the plugin's kinds.
    const QUIET_CONFIG: &str = r#"import "afkd"; import "svc:manual"; import "ai:claude"

scribe :: agent(claude) {
  timeout 5m
  model   "haiku"
}

quiet :: service(manual) {
  jail unconfined
  on_run proc(run: afkd.Run) {
    _ = ask scribe("記録: note it")
  }
}
"#;

    #[test]
    fn holders_under_a_v2_config_name_a_service_on_a_trigger_kind_and_an_agent_reached_through_a_proc(
    ) {
        // Two installs share the leaf `kanban` and every kind name; only the imported one is
        // held, because a v2 kind is keyed by its install (`@acme/kanban.card`).
        let acme = crate::testutil::manifest_v2::kanban_fixture("@acme/kanban");
        let other = crate::testutil::manifest_v2::kanban_fixture("@other/kanban");
        let (root, entry, plugins) = v2_tree(&[
            ("plugins/@acme/kanban/afkd-plugin.toml", &acme),
            ("plugins/@other/kanban/afkd-plugin.toml", &other),
            ("daemon.afk", KANBAN_HOLDING_CONFIG),
        ]);
        let (config, warnings) = config_at(&entry, &plugins, crate::testutil::agents());
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(config.is_some(), "the holding config loads");
        let plugins_root = root.path().join(PLUGINS_SUBDIR_LEAF);
        assert_eq!(
            config_holders("@acme/kanban", &plugins_root, config.as_ref()),
            [
                "trigger card is held by service cards",
                "worker fast is held by service cards (agent fast)",
            ]
        );
        assert!(
            config_holders("@other/kanban", &plugins_root, config.as_ref()).is_empty(),
            "a same-named kind under another install is a different kind"
        );

        // The negative control: the same plugins under a config that only sends to
        // `claude` hold nothing, so the refusal is not a constant.
        fs::write(&entry, QUIET_CONFIG).expect("rewrite the config");
        let (config, warnings) = config_at(&entry, &plugins, crate::testutil::agents());
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(config.is_some(), "the quiet config loads");
        assert_eq!(
            config_holders("@acme/kanban", &plugins_root, config.as_ref()),
            [] as [String; 0]
        );
    }

    /// A realistic proto 2 **conf pack**: a manifest and an agent file, installed as
    /// `@local/notes`.
    const V2_CONF_PACK: [(&str, &str); 2] = [
        (
            "plugins/@local/notes/afkd-plugin.toml",
            "# afkd-notes — a working recipe for a note-taking board.\nname = \"notes\"\n\
             version = \"1.2.0\"\nproto = 2\nshape = \"conf-pack\"\n\
             source = \"https://github.com/example/afkd-notes\"\n",
        ),
        (
            "plugins/@local/notes/agents.afk",
            "import \"ai:claude\"\n\nscribe :: agent(claude) { timeout 5m; model \"haiku\" }\n",
        ),
    ];

    #[test]
    fn an_import_still_reports_through_an_unrelated_config_fault() {
        // Edges, not validity: a config broken elsewhere still imports what it imports —
        // and a host that has written no config at all is not nagged about one.
        let entry = "import \"afkd\"; import \"svc:manual\"\n\nimport \"@local/notes\"\n\n\
                     standup :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    \
                     undefined_proc(run)\n  }\n}\n";
        let mut all = V2_CONF_PACK.to_vec();
        all.push(("daemon.afk", entry));
        let (root, path, plugins) = v2_tree(&all);
        let outcome = crate::configload::collecting(&path, &plugins, crate::testutil::agents());
        assert!(!outcome.errors.is_empty(), "the config does not load");
        assert_eq!(
            config_imports("@local/notes", &path, &plugins, crate::testutil::agents()),
            [format!(
                "`{}:3` imports `@local/notes`",
                root.path().join("daemon.afk").display()
            )]
        );
        assert_eq!(
            config_imports(
                "@local/notes",
                &root.path().join("absent.afk"),
                &plugins,
                crate::testutil::agents(),
            ),
            [] as [String; 0]
        );
    }

    /// A realistic proto 2 provider with no kind at all, only an action: nothing of it can be
    /// held, so only an import ties a config to it. Installed as `@local/relay`.
    const V2_RELAY: (&str, &str) = (
        "plugins/@local/relay/afkd-plugin.toml",
        "# afkd-relay — posts a note to the team's channel.\nname = \"relay\"\n\
         version = \"0.1.0\"\nproto = 2\nshape = \"provider\"\n\
         source = \"https://github.com/example/afkd-relay\"\nexec = \"afkd-relay\"\n\n\
         [[action]]\nname = \"note\"\n\n  [[action.param]]\n  name = \"text\"\n  \
         type = \"str\"\n  required = true\n",
    );

    /// A config that imports `@local/relay` on line 3 and calls its action from a slot.
    const RELAY_IMPORTING_CONFIG: &str = r#"import "afkd"; import "svc:manual"

import "@local/relay"

standup :: service(manual) {
  on_run proc(run: afkd.Run) {
    relay.note("write up the standup — 記録 ✓")
  }
}
"#;

    /// [`RELAY_IMPORTING_CONFIG`]'s service with the import and the call taken out.
    const RELAY_QUIET_CONFIG: &str = r#"import "afkd"; import "svc:manual"

standup :: service(manual) {
  on_run proc(run: afkd.Run) {
    $ echo standup
  }
}
"#;

    #[test]
    fn an_imported_action_only_provider_is_refused_and_goes_once_the_import_does() {
        let (root, entry, _) = v2_tree(&[
            V2_RELAY,
            (
                "plugin-state/@local/relay/token.json",
                "{\"token\":\"relay — トークン\"}",
            ),
            ("daemon.afk", RELAY_IMPORTING_CONFIG),
        ]);
        let root = root.path();
        let state_root = root.join("plugin-state");
        let manifest = root.join(V2_RELAY.0);
        let token = state_root.join("@local/relay/token.json");

        let fault = uninstall_under(
            "@local/relay",
            root,
            Some(&state_root),
            crate::testutil::agents(),
        )
        .expect_err("an imported provider is refused");
        let import = format!("`{}:3` imports `@local/relay`", entry.display());
        let PluginVerbError::ImportedBy { plugin, imports } = &fault else {
            panic!("refused for its import, got {fault:?}");
        };
        assert_eq!(plugin, "@local/relay");
        assert_eq!(imports, std::slice::from_ref(&import));
        assert_eq!(
            fault.to_string(),
            format!(
                "plugin `@local/relay` is still imported by the config — {import}; take the \
                 `import` out first, then try again"
            )
        );
        assert!(manifest.is_file(), "the plugin is left");
        assert!(token.is_file(), "its state directory is left");
        assert!(!root.join(STAGING_LEAF).exists(), "nothing was staged");

        // The negative control: with the import gone, the same plugin goes, state and all.
        fs::write(&entry, RELAY_QUIET_CONFIG).expect("rewrite the config");
        let report = uninstall_under(
            "@local/relay",
            root,
            Some(&state_root),
            crate::testutil::agents(),
        )
        .expect("an unimported provider uninstalls");
        assert_eq!(
            report,
            UninstallReport {
                name: "@local/relay".into(),
                warnings: Vec::new(),
            },
            "the quiet config loads clean"
        );
        assert!(
            !root.join("plugins/@local").exists(),
            "the plugin and its scope go"
        );
        assert!(!state_root.exists(), "its state directory goes");
        assert!(
            !root.join(STAGING_LEAF).exists(),
            "the staging root is cleaned up"
        );
    }

    #[test]
    fn an_update_report_tallies_and_gates_on_the_whole_sweep() {
        let report = UpdateReport {
            plugins: vec![
                PluginUpdate {
                    name: "linear".into(),
                    outcome: UpdateOutcome::Refused {
                        version: "0.4.0".into(),
                        holders: vec!["trigger linear is held by service cards".into()],
                        problems: vec![
                            "daemon.afk:15:3: error: unknown setting \"team\" for service(linear)"
                                .into(),
                        ],
                    },
                },
                PluginUpdate {
                    name: "notify".into(),
                    outcome: UpdateOutcome::Advanced {
                        from: "0.3.1".into(),
                        to: "0.4.0".into(),
                    },
                },
                PluginUpdate {
                    name: "web".into(),
                    outcome: UpdateOutcome::AlreadyCurrent {
                        version: "1.0.0".into(),
                    },
                },
                PluginUpdate {
                    name: "kanban".into(),
                    outcome: UpdateOutcome::Restored { to: "0.2.0".into() },
                },
            ],
            warnings: Vec::new(),
        };
        // A restored plugin is counted as advanced.
        assert_eq!(report.tally(), [2, 1, 1, 0]);
        assert!(
            !report.ok(),
            "a sweep in which anything was refused is exit 1, however much else advanced"
        );

        let clean = UpdateReport {
            plugins: report.plugins.iter().skip(1).cloned().collect::<Vec<_>>(),
            warnings: Vec::new(),
        };
        assert_eq!(clean.tally(), [2, 1, 0, 0]);
        assert!(clean.ok());
    }

    #[test]
    fn a_name_that_is_not_installed_names_the_nearest_one() {
        let installed = vec![
            InstalledPlugin {
                name: "linear".into(),
                version: "0.3.1".into(),
                proto: crate::plugins::PROTO_V2,
                shape: PluginShape::Provider,
                source: "https://github.com/example/afkd-linear".into(),
                kinds: vec!["service linear".into()],
                skills: Vec::new(),
                exec: Some(PathBuf::from("/srv/plugins/linear/afkd-linear")),
                dir: PathBuf::from("/srv/plugins/linear"),
                schema: afkd_lang::PluginSchema::default(),
                declares_build: false,
                state_dir: None,
            },
            InstalledPlugin {
                name: "notify".into(),
                version: "1.0.0".into(),
                proto: crate::plugins::PROTO_V2,
                shape: PluginShape::Companion,
                source: "/srv/plugins/notify".into(),
                kinds: Vec::new(),
                skills: Vec::new(),
                exec: Some(PathBuf::from("/srv/plugins/notify/notify")),
                dir: PathBuf::from("/srv/plugins/notify"),
                schema: afkd_lang::PluginSchema::default(),
                declares_build: false,
                state_dir: None,
            },
        ];
        let fault = find_installed(&installed, "linaer").expect_err("a typo is not installed");
        let rendered = fault.to_string();
        assert!(rendered.contains("`linaer`"), "{rendered}");
        assert!(rendered.contains("did you mean `linear`"), "{rendered}");

        // Nothing close enough earns no hint rather than a misleading one.
        let fault = find_installed(&installed, "something-else").expect_err("not installed");
        assert!(!fault.to_string().contains("did you mean"), "{fault}");

        find_installed(&installed, "notify").expect("an installed name resolves");

        // A bare name installed under `@local` is named outright: no edit distance reaches
        // `@local/kanban` from `kanban`.
        let mut local = installed.clone();
        local[0].name = "@local/kanban".into();
        let fault = find_installed(&local, "kanban").expect_err("the bare name is not listed");
        assert!(
            fault.to_string().contains("did you mean `@local/kanban`"),
            "{fault}"
        );
    }

    /// Plants a proto 2 `kanban` source tree at `<root>/<dir>`, its manifest declaring
    /// `name` with `edit` applied — how a test makes one rule the thing under test.
    fn plant_kanban(
        root: &Path,
        dir: &str,
        name: &str,
        edit: &dyn Fn(String) -> String,
    ) -> PathBuf {
        plant_source(
            root,
            dir,
            &edit(crate::testutil::manifest_v2::kanban_fixture(name)),
        )
    }

    /// `[[value]]` tables for each of `names`, of whatever type.
    fn values(names: &[&str]) -> String {
        names.iter().fold(String::new(), |mut out, name| {
            let _ = writeln!(out, "\n[[value]]\nname = \"{name}\"\ntype = \"str\"");
            out
        })
    }

    /// Hand-places a proto 2 `kanban` at `<plugins root>/<dir>` declaring `name` at 0.1.0,
    /// its recorded source a checkout at 0.2.0 declaring `upstream`, its manifest with `edit`
    /// applied — what `update` meets on a host that installed it before `@local`, or since.
    fn placed_for_update(
        root: &Path,
        dir: &str,
        name: &str,
        upstream: &str,
        edit: &dyn Fn(String) -> String,
    ) -> InstalledPlugin {
        let source = plant_kanban(root, "upstream", upstream, &|m| {
            edit(m.replace("version = \"0.1.0\"", "version = \"0.2.0\""))
        });
        let plugins_root = root.join("config").join("plugins");
        let placed = plugins_root.join(dir);
        fs::create_dir_all(&placed).expect("mk placed");
        let manifest = crate::testutil::manifest_v2::kanban_fixture(name).replace(
            "https://example.com/afkd-kanban",
            &source.display().to_string(),
        );
        fs::write(placed.join(MANIFEST_FILENAME), manifest).expect("write placed");
        let installed = installed_under(&plugins_root);
        assert_eq!(installed.len(), 1, "the placed plugin loads");
        installed.into_iter().next().expect("one")
    }

    fn advance_placed(
        root: &Path,
        entry: &InstalledPlugin,
        holders: Vec<String>,
    ) -> Result<UpdateOutcome, PluginVerbError> {
        let plugins_root = root.join("config").join("plugins");
        advance(
            entry,
            &plugins_root,
            &root.join("config"),
            Check::Record(holders),
            crate::testutil::agents(),
            &ChildProcessGroups::new(),
            &|_| {},
        )
    }

    fn placed_version(root: &Path, dir: &str) -> String {
        let path = root
            .join("config/plugins")
            .join(dir)
            .join(MANIFEST_FILENAME);
        manifest_facts(&path).expect("placed manifest").version
    }

    /// `manifest` as this afkd refuses it: a setting written with the type `string`, which
    /// only `str` replaced.
    fn written_with_string(manifest: &str) -> String {
        let refused = manifest.replacen("type = \"str\"", "type = \"string\"", 1);
        assert_ne!(refused, manifest, "the fixture has a `str` to turn");
        refused
    }

    /// Hand-places a `kanban` at `<plugins root>/<dir>` whose manifest this afkd refuses,
    /// recording a checkout at 0.2.0 declaring `upstream`, its manifest with `edit` applied.
    fn placed_refused(
        root: &Path,
        dir: &str,
        name: &str,
        upstream: &str,
        edit: &dyn Fn(String) -> String,
    ) -> RefusedPlugin {
        let source = plant_kanban(root, "upstream", upstream, &|m| {
            edit(m.replace("version = \"0.1.0\"", "version = \"0.2.0\""))
        });
        let plugins_root = root.join("config").join("plugins");
        let placed = plugins_root.join(dir);
        fs::create_dir_all(&placed).expect("mk placed");
        let manifest =
            written_with_string(&crate::testutil::manifest_v2::kanban_fixture(name).replace(
                "https://example.com/afkd-kanban",
                &source.display().to_string(),
            ));
        fs::write(placed.join(MANIFEST_FILENAME), manifest).expect("write placed");
        assert!(
            installed_under(&plugins_root).is_empty(),
            "it does not load"
        );
        match placed_under(&plugins_root).as_slice() {
            [Placed::Refused(refused)] => refused.clone(),
            other => panic!("one refused plugin, got {other:?}"),
        }
    }

    fn restore_placed(
        root: &Path,
        refused: &RefusedPlugin,
    ) -> Result<UpdateOutcome, PluginVerbError> {
        restore(
            refused,
            Asked::ByName,
            &root.join("config").join("plugins"),
            &root.join("config"),
            &ChildProcessGroups::new(),
            &|_| {},
        )
    }

    #[test]
    fn a_sweep_never_asks_the_index_for_a_plugin_whose_manifest_cannot_be_read() {
        let root = tempfile::tempdir().expect("tempdir");
        let plugins_root = root.path().join("config").join("plugins");
        let manifest = plugins_root.join("kanban").join(MANIFEST_FILENAME);
        fs::create_dir_all(manifest.parent().expect("dir")).expect("mk placed");
        fs::write(&manifest, "this is not toml at all {{{").expect("write placed");
        let refused = match placed_under(&plugins_root).as_slice() {
            [Placed::Refused(refused)] => refused.clone(),
            other => panic!("one refused plugin, got {other:?}"),
        };
        assert_eq!(refused.source, None, "nothing readable records a source");

        let fault = restore(
            &refused,
            Asked::InSweep,
            &plugins_root,
            &root.path().join("config"),
            &ChildProcessGroups::new(),
            &|event| panic!("a sweep reported {event:?}"),
        )
        .expect_err("a sweep has no source to restore from");
        assert!(
            matches!(&fault, PluginVerbError::NoRecordedSource { name } if name == "kanban"),
            "{fault:?}"
        );
        assert!(fault.to_string().contains("afkd update kanban"), "{fault}");
        assert_eq!(
            fs::read(&manifest).expect("still there"),
            b"this is not toml at all {{{"
        );
        assert!(
            !root.path().join("config").join(STAGING_LEAF).exists(),
            "no staging root"
        );
    }

    #[test]
    fn a_plugin_whose_manifest_does_not_load_is_restored_from_its_recorded_source() {
        let root = tempfile::tempdir().expect("tempdir");
        let refused = placed_refused(root.path(), "kanban", "kanban", "kanban", &|m| m);
        assert!(
            refused.source.is_some(),
            "the lenient read finds the source"
        );
        // The organization that installed it keeps it.
        let placed = root.path().join("config/plugins/kanban");
        fs::write(placed.join(INSTALLED_FOR_FILENAME), "acme\n").expect("mark");

        assert_eq!(
            restore_placed(root.path(), &refused).expect("restored"),
            UpdateOutcome::Restored { to: "0.2.0".into() }
        );
        let loaded = installed_under(&root.path().join("config/plugins"));
        assert_eq!(loaded.len(), 1, "the placed manifest loads");
        assert_eq!(loaded[0].version, "0.2.0");
        assert_eq!(organization_of(&placed).as_deref(), Some("acme"));
        assert!(
            !root.path().join("config").join(STAGING_LEAF).exists(),
            "the staging root is cleaned up"
        );
    }

    #[test]
    fn a_source_that_still_declares_a_refused_manifest_leaves_the_plugin_as_it_was() {
        let root = tempfile::tempdir().expect("tempdir");
        let refused = placed_refused(root.path(), "kanban", "kanban", "kanban", &|m| {
            written_with_string(&m)
        });
        let manifest = refused.dir.join(MANIFEST_FILENAME);
        let before = fs::read(&manifest).expect("placed manifest");

        let fault = restore_placed(root.path(), &refused).expect_err("still refused");
        assert!(
            matches!(&fault, PluginVerbError::Manifest { problem, .. } if problem.contains("string")),
            "{fault:?}"
        );
        assert_eq!(fs::read(&manifest).expect("still there"), before);
        assert!(
            !root.path().join("config").join(STAGING_LEAF).exists(),
            "the staging root is cleaned up"
        );
    }

    #[test]
    fn a_source_that_declares_another_plugin_is_refused_for_a_refused_plugin_too() {
        let root = tempfile::tempdir().expect("tempdir");
        let refused = placed_refused(root.path(), "kanban", "kanban", "other", &|m| m);
        let manifest = refused.dir.join(MANIFEST_FILENAME);
        let before = fs::read(&manifest).expect("placed manifest");

        match restore_placed(root.path(), &refused) {
            Err(PluginVerbError::Renamed {
                installed,
                declared,
            }) => assert_eq!(
                (installed.as_str(), declared.as_str()),
                ("kanban", "@local/other")
            ),
            other => panic!("a rename is refused, got {other:?}"),
        }
        assert_eq!(fs::read(&manifest).expect("still there"), before);
    }

    #[test]
    fn update_finds_a_refused_manifest_and_a_bare_directory_by_name_and_hints_a_typo() {
        let root = tempfile::tempdir().expect("tempdir");
        let plugins_root = root.path().join("plugins");
        plant_source(
            &plugins_root,
            "linear",
            &linear_manifest("0.3.1", None, "provider"),
        );
        plant_source(
            &plugins_root,
            "kanban",
            &written_with_string(&crate::testutil::manifest_v2::kanban_fixture("kanban")),
        );
        // A stray directory with no manifest at all, which `install` calls installed too.
        fs::create_dir_all(plugins_root.join("notes")).expect("mk notes");

        let placed = placed_under(&plugins_root);
        let names: Vec<&str> = placed.iter().map(Placed::name).collect();
        assert_eq!(
            names,
            ["kanban", "linear"],
            "both kinds, in directory order"
        );

        let found = |name: &str| find_placed(&plugins_root, &placed, name);
        assert!(matches!(found("linear"), Ok(Placed::Loads(_))));
        match found("kanban") {
            Ok(Placed::Refused(refused)) => assert!(refused.source.is_some()),
            other => panic!("a refused manifest is found: {other:?}"),
        }
        match found("notes") {
            Ok(Placed::Refused(refused)) => {
                assert_eq!(refused.source, None);
                assert_eq!(refused.dir, plugins_root.join("notes"));
            }
            other => panic!("a bare directory is found: {other:?}"),
        }

        for (typo, nearest) in [("linaer", "linear"), ("kanbna", "kanban")] {
            let fault = found(typo).expect_err("a typo is not installed");
            assert!(
                fault
                    .to_string()
                    .contains(&format!("did you mean `{nearest}`")),
                "{fault}"
            );
        }
        let fault = found("something-else").expect_err("not installed");
        assert!(!fault.to_string().contains("did you mean"), "{fault}");
        // A name no directory spells, and a path that is no usable name, are not installed.
        assert!(found("../plugins").is_err());
    }

    #[test]
    fn update_of_a_flat_or_local_plugin_advances_it_in_place_or_refuses_a_rename() {
        // A plugin placed before `@local` (flat) or since (`@local/…`, its manifest still
        // unscoped) advances where it is — update never moves it — and a flat one whose
        // source now declares another name is refused, untouched.
        for (dir, upstream, want) in [
            ("kanban", "kanban", Ok("@local/kanban")),
            ("@local/kanban", "kanban", Ok("kanban")),
            ("kanban", "other", Err(("kanban", "@local/other"))),
        ] {
            let root = tempfile::tempdir().expect("tempdir");
            let entry = placed_for_update(root.path(), dir, "kanban", upstream, &|m| m);
            assert_eq!(entry.name, dir);
            match (advance_placed(root.path(), &entry, Vec::new()), want) {
                (Ok(outcome), Ok(_)) => {
                    assert_eq!(
                        outcome,
                        UpdateOutcome::Advanced {
                            from: "0.1.0".into(),
                            to: "0.2.0".into()
                        },
                        "{dir}"
                    );
                    assert_eq!(placed_version(root.path(), dir), "0.2.0", "{dir}");
                }
                (
                    Err(PluginVerbError::Renamed {
                        installed,
                        declared,
                    }),
                    Err(renamed),
                ) => {
                    assert_eq!((installed.as_str(), declared.as_str()), renamed);
                    assert_eq!(placed_version(root.path(), dir), "0.1.0", "untouched");
                }
                (got, want) => panic!("{dir} ← {upstream}: {got:?}, wanted {want:?}"),
            }
            let elsewhere = want.unwrap_or("@local");
            assert!(
                !root.path().join("config/plugins").join(elsewhere).exists(),
                "{dir}: nothing is placed at {elsewhere}"
            );
        }
    }

    #[test]
    fn an_update_keeps_the_mark_a_plugin_was_installed_with() {
        // The new version is installed for whom the old one was: an organization's plugin stays
        // its, and the operator's stays theirs though the new tree ships a mark.
        for (placed_mark, shipped_mark, want) in [
            (Some("acme\n"), None, Some("acme")),
            (None, Some("acme\n"), None),
        ] {
            let root = tempfile::tempdir().expect("tempdir");
            let entry = placed_for_update(root.path(), "@local/kanban", "kanban", "kanban", &|m| m);
            if let Some(text) = placed_mark {
                fs::write(entry.dir.join(INSTALLED_FOR_FILENAME), text).expect("mark placed");
            }
            if let Some(text) = shipped_mark {
                fs::write(
                    root.path().join("upstream").join(INSTALLED_FOR_FILENAME),
                    text,
                )
                .expect("ship a mark");
            }
            assert_eq!(
                advance_placed(root.path(), &entry, Vec::new()).expect("advances"),
                UpdateOutcome::Advanced {
                    from: "0.1.0".into(),
                    to: "0.2.0".into()
                }
            );
            assert_eq!(placed_version(root.path(), "@local/kanban"), "0.2.0");
            assert_eq!(
                organization_of(&entry.dir).as_deref(),
                want,
                "placed {placed_mark:?}, shipped {shipped_mark:?}"
            );
        }
    }

    /// Places `@acme/kanban` 0.1.0 under [`KANBAN_HOLDING_CONFIG`], its source a 0.2.0 with
    /// `edit` applied, and runs the sweep's unit of work on it as `update` would: the placed
    /// manifest's bytes beforehand, and the outcome.
    fn update_held_kanban(
        root: &Path,
        edit: &dyn Fn(String) -> String,
    ) -> (Vec<u8>, UpdateOutcome) {
        let name = "@acme/kanban";
        let entry = placed_for_update(root, name, name, name, edit);
        let config_dir = root.join("config");
        let entry_file = config_dir.join(ENTRY_FILENAME);
        fs::write(&entry_file, KANBAN_HOLDING_CONFIG).expect("write the config");
        let plugins_root = config_dir.join(PLUGINS_SUBDIR_LEAF);
        let plugins = Plugins::load_from(&plugins_root).0;
        let (config, warnings) = config_at(&entry_file, &plugins, crate::testutil::agents());
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(config.is_some(), "the holding config loads against 0.1.0");
        let placed = fs::read(entry.dir.join(MANIFEST_FILENAME)).expect("placed manifest");
        let outcome = advance_one(
            &entry,
            &plugins_root,
            &config_dir,
            config.as_ref(),
            crate::testutil::agents(),
            &ChildProcessGroups::new(),
            &|_| {},
        );
        (placed, outcome)
    }

    /// `manifest` without the table that begins at `head`, up to the next table at its depth
    /// or shallower; panics if `head` is absent, so a fixture edit cannot go vacuous.
    fn without_table(manifest: &str, head: &str) -> String {
        let start = manifest.find(head).expect("the table is in the fixture");
        let indent = &head[..head.find("[[").expect("a table head")];
        let rest = &manifest[start + head.len()..];
        // The next table header at this depth or shallower: a sibling, or the parent's.
        let end = rest
            .match_indices('\n')
            .map(|(at, _)| at + 1)
            .find(|&at| {
                let line = &rest[at..];
                let depth = line.len() - line.trim_start_matches(' ').len();
                line.trim_start_matches(' ').starts_with("[[") && depth <= indent.len()
            })
            .map_or(manifest.len(), |at| start + head.len() + at);
        format!("{}{}", &manifest[..start], &manifest[end..])
    }

    #[test]
    fn a_held_plugin_advances_when_the_config_still_loads_against_its_new_version() {
        // The new version adds an optional setting: `cards` and `fast` still load, so the
        // plugin they hold advances.
        let root = tempfile::tempdir().expect("tempdir");
        let board = "  [[kind.setting]]\n  name = \"board\"\n";
        let (_, outcome) = update_held_kanban(root.path(), &|m| {
            assert!(m.contains(board), "the fixture declares `board`");
            m.replacen(
                board,
                &format!("  [[kind.setting]]\n  name = \"swimlane\"\n  type = \"str\"\n\n{board}"),
                1,
            )
        });
        assert_eq!(
            outcome,
            UpdateOutcome::Advanced {
                from: "0.1.0".into(),
                to: "0.2.0".into()
            }
        );
        assert_eq!(placed_version(root.path(), "@acme/kanban"), "0.2.0");
        assert!(!root.path().join("config").join(STAGING_LEAF).exists());
    }

    #[test]
    fn a_held_plugin_whose_new_version_breaks_the_config_is_refused_naming_each_service_and_error()
    {
        // Each leg is a 0.2.0 the holding config no longer loads against. The kind-gone leg
        // also proves the trial drops the old kinds: were `fast` still resolvable, it would pass.
        // Each leg's error is pinned by where the config uses what broke and one fragment;
        // the message's wording is the language's.
        type Edit = dyn Fn(String) -> String;
        let legs: [(&str, &Edit, [&str; 2]); 3] = [
            (
                "kind gone",
                &|m| without_table(&m, "[[kind]]\nname = \"fast\"\n"),
                ["daemon.afk:5:15: error: ", "\"kanban.fast\""],
            ),
            (
                "setting gone",
                &|m| without_table(&m, "  [[kind.setting]]\n  name = \"board\"\n"),
                ["daemon.afk:20:3: error: ", "\"board\""],
            ),
            (
                "type changed",
                &|m| {
                    let board = "  name = \"board\"\n  type = \"str\"\n";
                    assert!(m.contains(board), "the fixture declares `board` a string");
                    m.replacen(board, "  name = \"board\"\n  type = \"int\"\n", 1)
                },
                ["daemon.afk:20:9: error: ", "int"],
            ),
        ];
        for (label, edit, [located, fragment]) in legs {
            let root = tempfile::tempdir().expect("tempdir");
            let (before, outcome) = update_held_kanban(root.path(), edit);
            let UpdateOutcome::Refused {
                version,
                holders,
                problems,
            } = outcome
            else {
                panic!("{label}: {outcome:?}");
            };
            assert_eq!(version, "0.2.0", "{label}");
            assert_eq!(
                holders,
                [
                    "trigger card is held by service cards",
                    "worker fast is held by service cards (agent fast)",
                ],
                "{label}"
            );
            assert!(!problems.is_empty(), "{label}");
            for problem in &problems {
                assert!(problem.starts_with("daemon.afk:"), "{label}: {problem}");
            }
            assert!(
                problems
                    .iter()
                    .any(|p| p.starts_with(located) && p.contains(fragment)),
                "{label}: {problems:?}"
            );
            assert_eq!(
                placed_version(root.path(), "@acme/kanban"),
                "0.1.0",
                "{label}"
            );
            let placed = root
                .path()
                .join("config/plugins/@acme/kanban")
                .join(MANIFEST_FILENAME);
            assert_eq!(
                fs::read(placed).expect("placed"),
                before,
                "{label}: untouched"
            );
            assert!(
                !root.path().join("config").join(STAGING_LEAF).exists(),
                "{label}"
            );
        }
    }

    /// The configurations a joined daemon runs, each `(name, daemon.afk)`.
    fn held(configurations: &[(&str, &str)]) -> Vec<(String, BTreeMap<String, String>)> {
        configurations
            .iter()
            .map(|(name, daemon)| {
                let files = BTreeMap::from([(ENTRY_FILENAME.to_owned(), (*daemon).to_owned())]);
                ((*name).to_owned(), files)
            })
            .collect()
    }

    /// [`update_imported_under`] of `name` under `root`'s config directory, checked against
    /// `configurations`.
    fn update_held(
        root: &Path,
        name: &str,
        configurations: &[(String, BTreeMap<String, String>)],
    ) -> UpdateOutcome {
        update_imported_under(
            name,
            &root.join("config"),
            configurations,
            crate::testutil::agents(),
        )
    }

    #[test]
    fn a_joined_update_moves_an_imported_plugin_once_keeping_its_mark() {
        let root = tempfile::tempdir().expect("tempdir");
        let name = "@acme/kanban";
        let entry = placed_for_update(root.path(), name, name, name, &|m| m);
        fs::write(entry.dir.join(INSTALLED_FOR_FILENAME), "acme\n").expect("mark placed");
        let configurations = held(&[
            ("develop", KANBAN_HOLDING_CONFIG),
            ("媒体 builds", KANBAN_HOLDING_CONFIG),
        ]);
        assert_eq!(
            update_held(root.path(), name, &configurations),
            UpdateOutcome::Advanced {
                from: "0.1.0".into(),
                to: "0.2.0".into()
            }
        );
        assert_eq!(placed_version(root.path(), name), "0.2.0");
        assert_eq!(organization_of(&entry.dir).as_deref(), Some("acme"));
        assert!(!root.path().join("config").join(STAGING_LEAF).exists());

        // The source changes without raising its version: nothing moves, a byte included.
        let upstream = root.path().join("upstream").join(MANIFEST_FILENAME);
        let mut edited = fs::read_to_string(&upstream).expect("the source's manifest");
        edited.push_str("# 監視 — an edit that raises no version\n");
        fs::write(&upstream, edited).expect("edit the source");
        let placed = fs::read(entry.dir.join(MANIFEST_FILENAME)).expect("placed manifest");
        assert_eq!(
            update_held(root.path(), name, &configurations),
            UpdateOutcome::AlreadyCurrent {
                version: "0.2.0".into()
            }
        );
        assert_eq!(
            fs::read(entry.dir.join(MANIFEST_FILENAME)).expect("placed manifest"),
            placed
        );

        // A flat plugin answers to the name a configuration imports it by.
        let flat = tempfile::tempdir().expect("tempdir");
        placed_for_update(flat.path(), "kanban", "kanban", "kanban", &|m| m);
        assert_eq!(
            update_held(flat.path(), "@local/kanban", &[]),
            UpdateOutcome::Advanced {
                from: "0.1.0".into(),
                to: "0.2.0".into()
            }
        );
        assert_eq!(placed_version(flat.path(), "kanban"), "0.2.0");
    }

    #[test]
    fn a_joined_update_adding_a_load_error_is_refused_and_one_fixing_an_error_moves() {
        // 0.2.0 drops the worker kind `fast`: `develop` holds it and gains an error, while
        // `quiet` imports the plugin and uses none of its kinds, so it gains none.
        let root = tempfile::tempdir().expect("tempdir");
        let name = "@acme/kanban";
        let entry = placed_for_update(root.path(), name, name, name, &|m| {
            without_table(&m, "[[kind]]\nname = \"fast\"\n")
        });
        let quiet = QUIET_CONFIG.replace(
            "import \"ai:claude\"\n",
            "import \"ai:claude\"\nimport \"@acme/kanban\"\n",
        );
        let before = fs::read(entry.dir.join(MANIFEST_FILENAME)).expect("placed manifest");
        let outcome = update_held(
            root.path(),
            name,
            &held(&[("develop", KANBAN_HOLDING_CONFIG), ("quiet", &quiet)]),
        );
        let UpdateOutcome::Refused {
            version,
            holders,
            problems,
        } = outcome
        else {
            panic!("{outcome:?}");
        };
        assert_eq!(version, "0.2.0");
        assert_eq!(holders, ["configuration develop imports it"]);
        assert!(
            problems
                .iter()
                .all(|problem| problem.starts_with("develop: daemon.afk:")),
            "{problems:?}"
        );
        assert!(
            problems.iter().any(
                |problem| problem.starts_with("develop: daemon.afk:5:15: error: ")
                    && problem.contains("\"kanban.fast\"")
            ),
            "{problems:?}"
        );
        assert_eq!(
            fs::read(entry.dir.join(MANIFEST_FILENAME)).expect("placed manifest"),
            before,
            "untouched"
        );
        assert!(!root.path().join("config").join(STAGING_LEAF).exists());

        // 0.2.0 adds the setting `swimlane` the configuration already sets: 0.1.0 refuses it, so
        // the configuration does not load before the update, and the update fixes it. An error
        // of its own beside it, `evrey`, is one it had already.
        let root = tempfile::tempdir().expect("tempdir");
        let board = "  [[kind.setting]]\n  name = \"board\"\n";
        placed_for_update(root.path(), name, name, name, &|m| {
            m.replacen(
                board,
                &format!("  [[kind.setting]]\n  name = \"swimlane\"\n  type = \"str\"\n\n{board}"),
                1,
            )
        });
        let swimming = KANBAN_HOLDING_CONFIG
            .replace(
                "  board \"https://kanban.example/b/42/看板\"\n",
                "  board \"https://kanban.example/b/42/看板\"\n  swimlane \"泳ぐ — ops\"\n",
            )
            .replace(
                "quiet :: service(manual) {\n",
                "quiet :: service(manual) {\n  evrey 1h\n",
            );
        let configurations = held(&[("develop", &swimming)]);
        let installed = Plugins::load_from(&root.path().join("config").join(PLUGINS_SUBDIR_LEAF)).0;
        let had: Vec<String> = crate::configload::collecting_memory(
            &configurations[0].1,
            &installed,
            crate::testutil::agents(),
        )
        .errors
        .iter()
        .map(crate::configload::headline)
        .collect();
        assert!(
            had.iter().any(|error| error.contains("swimlane"))
                && had.iter().any(|error| error.contains("evrey")),
            "the configuration does not load against 0.1.0: {had:?}"
        );
        assert_eq!(
            update_held(root.path(), name, &configurations),
            UpdateOutcome::Advanced {
                from: "0.1.0".into(),
                to: "0.2.0".into()
            }
        );
    }

    #[test]
    fn a_joined_update_of_a_plugin_not_installed_or_whose_source_is_gone_fails_and_leaves_it() {
        let root = tempfile::tempdir().expect("tempdir");
        let name = "@acme/kanban";
        placed_for_update(root.path(), name, name, name, &|m| m);
        assert_eq!(
            update_held(root.path(), "@acme/jobs", &[]),
            UpdateOutcome::Failed {
                problem: "@acme/jobs is not installed on this machine".into()
            }
        );

        let upstream = root.path().join("upstream");
        fs::remove_dir_all(&upstream).expect("remove the source");
        let UpdateOutcome::Failed { problem } = update_held(root.path(), name, &[]) else {
            panic!("a gone source fails");
        };
        assert!(
            problem.contains(&upstream.display().to_string()),
            "the fault names the source: {problem}"
        );
        assert_eq!(placed_version(root.path(), name), "0.1.0");
        assert!(!root.path().join("config").join(STAGING_LEAF).exists());
    }

    #[test]
    fn the_index_may_move_a_legacy_plugin_only_within_its_release_directory() {
        // The bound on `update`'s one index lookup: the listed archive must sit in the very
        // directory the operator's recorded URL does, or the index could re-point a plugin
        // installed from one publisher at anyone's.
        let recorded = "https://github.com/acme/afkd-plugins/releases/download/linear/\
                        afkd-linear.tar.gz";
        let accepted = [
            "https://github.com/acme/afkd-plugins/releases/download/linear/\
             afkd-linear-{platform}.tar.gz",
            // Another asset name in the same tag, unicode and all, is still that tag.
            "https://github.com/acme/afkd-plugins/releases/download/linear/リニア.tar.gz",
        ];
        for listed in accepted {
            assert!(same_release_directory(recorded, listed), "{listed}");
        }
        let refused = [
            // Another tag of the same repository.
            "https://github.com/acme/afkd-plugins/releases/download/evil/\
             afkd-linear-{platform}.tar.gz",
            // Another repository on the same host.
            "https://github.com/mallory/afkd-plugins/releases/download/linear/\
             afkd-linear-{platform}.tar.gz",
            // Another host, and a host that merely begins with the trusted one.
            "https://evil.example/acme/afkd-plugins/releases/download/linear/x.tar.gz",
            "https://github.com.evil/acme/afkd-plugins/releases/download/linear/x.tar.gz",
            // The same path over another scheme, and with a different case.
            "http://github.com/acme/afkd-plugins/releases/download/linear/x.tar.gz",
            "https://GitHub.com/acme/afkd-plugins/releases/download/linear/x.tar.gz",
            // A deeper directory under the trusted one is not that directory.
            "https://github.com/acme/afkd-plugins/releases/download/linear/sub/x.tar.gz",
            // A query or fragment spelling the trusted directory after its own.
            "https://evil.example/x.tar.gz?x=/acme/afkd-plugins/releases/download/linear/",
            "https://github.com/acme/afkd-plugins/releases/download/linear/x.tar.gz#frag",
            // No directory at all.
            "afkd-linear-{platform}.tar.gz",
            "",
        ];
        for listed in refused {
            assert!(!same_release_directory(recorded, listed), "{listed:?}");
        }
        // A recorded URL with a query trusts nothing, even its own spelling.
        let queried = "https://plugins.internal/get?name=linear.tar.gz";
        assert!(!same_release_directory(queried, queried));
    }

    #[test]
    fn a_state_dir_goes_with_its_plugin_and_an_unnamed_anchor_is_a_warning() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("plugin-state");
        for plugin in ["@acme/kanban", "@acme/other"] {
            let dir = root.join(plugin);
            fs::create_dir_all(dir.join("cache")).expect("mk");
            fs::write(dir.join("token.json"), "{\"token\":\"tok — トークン\"}").expect("write");
        }

        // One plugin's directory goes, whole; its sibling and their scope stay.
        assert_eq!(
            remove_state_dir(Some(&root), "@acme/kanban").expect("removed"),
            Vec::<String>::new()
        );
        assert!(!root.join("@acme/kanban").exists());
        assert!(root.join("@acme/other/token.json").is_file());

        // The last one takes the scope and the root it leaves empty.
        remove_state_dir(Some(&root), "@acme/other").expect("removed");
        assert!(!root.exists(), "nothing of the state root is left");

        // A plugin that never ran a child has none, which is no fault.
        assert_eq!(
            remove_state_dir(Some(&root), "inbox").expect("nothing to remove"),
            Vec::<String>::new()
        );

        // With no state directory to read, nothing is touched and one sentence says so.
        fs::create_dir_all(root.join("@local/inbox")).expect("mk");
        let warnings = remove_state_dir(None, "inbox").expect("not refused");
        assert_eq!(
            warnings,
            [format!(
                "{}; the plugin's state directory, if it has one, is left",
                anchor_unset(Family::State)
            )]
        );
        assert!(root.join("@local/inbox").is_dir(), "nothing was touched");
    }
}

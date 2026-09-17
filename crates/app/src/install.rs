//! The three install verbs: `afkd install <source>`, `afkd update [NAME]` and
//! `afkd uninstall <NAME>` (ADR-0082 §10).
//!
//! [`crate::plugins`] discovers what is already under `<config dir>/plugins`; this module
//! is what puts it there, advances it, and takes it away. It is the **only** writer of
//! that tree, and it is reachable from an operator on a terminal and from nowhere else:
//! no daemon path, no config key and no reload calls anything here (ADR-0082 §12), so an
//! install is never a side effect of a running service.
//!
//! **Placement is atomic.** Every fetch lands in a staging directory under the config
//! directory, is validated there, and reaches the plugins root by a single `rename(2)`.
//! Every early return — a refused manifest, a failed fetch, a failed build, a panic —
//! drops [`StagingDir`], which clears the whole tree. So an interrupted install leaves
//! either the previous plugin or nothing, and never a half-written directory a later
//! `afkd plugins` trips over.
//!
//! **Installing runs a stranger's code, and says so.** A manifest may declare a `build`
//! line, which runs — through the ADR-0008 §7 spawn chokepoint, under a bound, in the
//! staged directory. There is no signature, no checksum and no publisher identity in this
//! cut; the one thing standing between an operator and a stranger's executable is that
//! they typed the source themselves. `docs/cli.md` and `docs/security-review.md` both say
//! so plainly rather than implying otherwise.
//!
//! **A name is resolved before anything else happens.** `install` takes a bare name too,
//! which [`crate::pluginindex`] turns into a source before this module's first effect — so
//! the index is read at most once per install, is never read for a URL or a path the
//! operator can spell, and is never read at all by `update` or `uninstall`, which work from
//! the source the placed manifest recorded.
//!
//! `update` and `uninstall` both read the config-of-record and refuse while a service
//! holds one of the plugin's kinds, naming that service. `install` needs no such check:
//! nothing is installed under that name yet, which is why it refuses an already-installed
//! plugin rather than swapping it silently.

use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Component, Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use afkd_config::nearest_keyword;
use afkd_engine::process::ProcessGroups;
use afkd_engine::sandbox::SandboxStack;
use afkd_system::{ChildProcessGroups, SpawnSpec, SpawnStdio};

use crate::factories::ProviderRegistry;
use crate::fetch::{fetch_into, FetchFault, PluginSource};
use crate::paths::{anchor_unset, config_dir, user_bin_dir, Family, PLUGINS_SUBDIR_LEAF};
use crate::pluginindex::{is_name, resolve, IndexFault};
use crate::plugins::{manifest_facts, InstalledPlugin, ManifestFacts, Shape, MANIFEST_FILENAME};
use crate::reconcile::{collect_reachable_refs, ReachableRefs};

/// How long a manifest-declared `build` may run before the install gives up on it.
///
/// Ten minutes covers a cold-cache release build of a compiled plugin, the realistic worst
/// case an author declares. A bound has to exist at all for the same reason the clone's
/// does — an unbounded child wedges the verb with no way to reach its process group — and
/// the number is documented in `docs/cli.md` so a timeout reads as a stated limit.
const BUILD_TIMEOUT: Duration = Duration::from_secs(600);

/// The staging root's leaf, under the **config directory** rather than inside the plugins
/// root: a staging tree carries a manifest, and a concurrent `afkd plugins` walking the
/// plugins root would report it as a plugin whose name disagrees with its directory. It is
/// still on the same filesystem as the plugins root, which is what makes the final
/// `rename(2)` atomic. The leading dot keeps it out of an operator's `ls`.
const STAGING_LEAF: &str = ".plugin-staging";

/// The prefix a `companion` plugin's entry point is placed under in `~/.local/bin`, so an
/// operator runs `afkd-web` — git's third-party-subcommand convention. A git-style
/// `afkd web` is deliberately **not** available: ADR-0029's first-word-wins rule reads a
/// bare word as the positional config `PATH`, so `afkd web` means "supervise the config
/// file named `web`", and reserving the installed set would make the CLI's grammar depend
/// on what happens to be installed.
const ENTRY_POINT_PREFIX: &str = "afkd-";

/// A successful `afkd install`: what was placed, and where it came from.
///
/// Data, not lines — the CLI owns the wording and the stream each part goes to (the
/// [`crate::ValidateCard`] idiom rather than [`crate::PluginsReport`]'s), because a
/// warning and a confirmation do not share a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallReport {
    /// The plugin's name, which is also its directory under the plugins root.
    pub name: String,
    /// The version its manifest declares.
    pub version: String,
    /// What it is — `provider`, `companion` or `conf-pack`.
    pub shape: String,
    /// The source as it was **recorded**: a URL verbatim, a local path canonicalised.
    pub source: String,
    /// The `afkd-<name>` entry point placed for a `companion`; `None` for every other
    /// shape, which afkd spawns itself and never puts on the operator's `PATH`.
    pub entry_point: Option<PathBuf>,
    /// Advisory sentences for stderr — today, that the entry point's directory is off
    /// `$PATH`. Never a failure on its own: the plugin *is* installed.
    pub warnings: Vec<String>,
}

/// A successful `afkd uninstall`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallReport {
    /// The plugin that was removed.
    pub name: String,
    /// The `afkd-<name>` entry point that went with it, if one was this install's.
    pub entry_point: Option<PathBuf>,
    /// Advisory sentences for stderr — today, that the config-of-record could not be read,
    /// so whether a service still names one of the plugin's kinds could not be checked.
    pub warnings: Vec<String>,
}

/// How one plugin fared in an `afkd update`.
///
/// A sweep is **per plugin**: a refusal or a fault on one is that one's outcome and the
/// next plugin is still attempted, because a plugin an operator installed is normally
/// named in their config — an aborting sweep would leave the no-argument form inert on
/// exactly the hosts it is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOutcome {
    /// It advanced from one version to another.
    Advanced {
        /// The version that was installed.
        from: String,
        /// The version now installed.
        to: String,
    },
    /// Its source declares the version already installed: nothing was built, nothing was
    /// swapped, and the placed tree was not touched.
    AlreadyCurrent {
        /// The version both sides agree on.
        version: String,
    },
    /// The config-of-record names one of its kinds, so it was left alone.
    Refused {
        /// One sentence per holder, each naming the service that holds the kind.
        holders: Vec<String>,
    },
    /// The fetch, the manifest, the validation or the build failed. The plugin is exactly
    /// as it was.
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
    /// How many plugins ended in each of the four outcomes, in
    /// `(advanced, already current, refused, failed)` order — what the CLI's trailing
    /// summary line is composed from.
    pub fn tally(&self) -> [usize; 4] {
        let mut counts = [0; 4];
        for entry in &self.plugins {
            let slot = match entry.outcome {
                UpdateOutcome::Advanced { .. } => 0,
                UpdateOutcome::AlreadyCurrent { .. } => 1,
                UpdateOutcome::Refused { .. } => 2,
                UpdateOutcome::Failed { .. } => 3,
            };
            counts[slot] += 1;
        }
        counts
    }

    /// Whether the whole sweep succeeded: every plugin advanced or was already current.
    ///
    /// `false` is exit 1 even when some plugins advanced — a script gating on
    /// `afkd update` must not read "most of them worked" as success, and ADR-0082 §10
    /// mints no new exit code for the partial case.
    pub fn ok(&self) -> bool {
        let [_, _, refused, failed] = self.tally();
        refused == 0 && failed == 0
    }
}

/// Why one of the three verbs did not do what it was asked.
///
/// Every variant names the plugin, the path or the command it is about: a refusal an
/// operator cannot act on is worse than none.
#[derive(Debug, thiserror::Error)]
pub enum PluginVerbError {
    /// No anchor resolves, so the plugins root cannot be located.
    #[error(
        "{} to install a plugin into its {PLUGINS_SUBDIR_LEAF}/",
        anchor_unset(Family::Config)
    )]
    HomeUnset,
    /// A `companion` was being installed with no `$HOME`, so its `afkd-<name>` entry
    /// point has nowhere to go. Refused rather than half-placed: `$AFKD_HOME` can resolve
    /// the plugins root without `$HOME`, and a companion whose entry point cannot exist is
    /// silently useless.
    #[error(
        "$HOME is not set, so the `{}{name}` entry point a companion plugin needs has \
         nowhere to go (it is the operator's own handle on a companion, placed beside \
         the daemon that runs it)",
        ENTRY_POINT_PREFIX
    )]
    NoUserBinDir {
        /// The plugin being installed.
        name: String,
    },
    /// A plugin of that name is already installed. **Never** an upgrade: a plugin can be a
    /// live service's trigger provider, and a silent swap would change what a running
    /// daemon does as a side effect of a command that reads like a first install.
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
    /// The source could not be fetched, or is not a source at all.
    ///
    /// Carried as the fetch layer's own **sentence** rather than its type: `fetch` is a
    /// private module, and every caller of these verbs prints the fault rather than
    /// matching it, so re-exporting eleven transport variants would widen this crate's
    /// public API for nobody.
    #[error("{0}")]
    Fetch(String),
    /// A bare name did not resolve through the published index — it is not listed, the
    /// index did not answer, or the index did not parse.
    #[error(transparent)]
    Index(#[from] IndexFault),
    /// The index resolved the name, and **that** source then failed to fetch.
    ///
    /// Worded so it can never be read as "no such plugin": the name *was* listed, and the
    /// URL it was listed at is named beside the fault the fetch left behind, so an operator
    /// knows the entry is fine and its author's host is not.
    #[error("the index resolves `{name}` to {resolved}, which could not be fetched: {problem}")]
    IndexedSource {
        /// The name as the operator typed it.
        name: String,
        /// The source the index resolved it to. Not spelled `source`, which `thiserror`
        /// reserves for the underlying error a variant wraps.
        resolved: String,
        /// The fetch layer's own sentence, unchanged.
        problem: String,
    },
    /// The fetched tree's manifest is missing, unreadable, or afkd cannot believe it. The
    /// `problem` is worded exactly as `afkd plugins` words a broken installed manifest, so
    /// an operator meets one vocabulary either way.
    #[error("{}: {problem}", path.display())]
    Manifest {
        /// The manifest that was read.
        path: PathBuf,
        /// The one-line problem.
        problem: String,
    },
    /// A kind the staged plugin declares is already provided by a plugin that is installed.
    /// Refused in staging by the same rule discovery would have refused it by once placed.
    #[error(
        "it declares {role} kind `{kind}`, which plugin `{other}` already provides; \
         uninstall that one first, or ask this plugin's author to rename the kind"
    )]
    KindCollision {
        /// `trigger` or `worker`.
        role: String,
        /// The kind both declare.
        kind: String,
        /// The plugin that already provides it.
        other: String,
    },
    /// The manifest's declared `build` line ran and failed. Its whole captured output is
    /// carried: an install that says only "the build failed" has thrown away the one thing
    /// the operator needs.
    #[error("the declared build `{command}` failed ({status}):\n{output}")]
    Build {
        /// The line, as the manifest declares it.
        command: String,
        /// Its exit code, the signal that ended it, or why it never started.
        status: String,
        /// Everything it wrote, stdout and stderr together, in the order they were read.
        output: String,
    },
    /// The build outlived [`BUILD_TIMEOUT`] and its whole process group was ended.
    #[error(
        "the declared build `{command}` did not finish within {}s and was cut short",
        seconds.as_secs()
    )]
    BuildTimedOut {
        /// The line, as the manifest declares it.
        command: String,
        /// The budget it exceeded.
        seconds: Duration,
    },
    /// Something that is not this plugin's own entry point already occupies the
    /// `afkd-<name>` name in `~/.local/bin`. Refused rather than clobbered: that directory
    /// is the operator's, and afkd may take away only what it put there.
    #[error(
        "{} already exists and is not this plugin's entry point; move it aside first",
        link.display()
    )]
    EntryPointTaken {
        /// The occupied path.
        link: PathBuf,
    },
    /// The recorded source now declares a **different** plugin than the one installed under
    /// that name. Advancing it would place a tree under a name this verb was never asked
    /// about — and, if something is already installed there, take that one out — so it is
    /// refused rather than guessed at.
    #[error(
        "its recorded source now declares plugin `{declared}`, not `{installed}`; \
         uninstall `{installed}` and install `{declared}` if that is what you meant"
    )]
    Renamed {
        /// The plugin as it is installed — the directory `update` was pointed at.
        installed: String,
        /// The name the fetched manifest declares now.
        declared: String,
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
    /// The config-of-record still `include`s files from the plugin's directory — the
    /// conf-pack shape's counterpart to [`Self::InUse`], and refused for the same reason.
    /// A pack's fragments are read *by the config that includes them*, so clearing the
    /// tree out from under a live `include` turns the next load into a missing-include
    /// fault at a path that no longer explains itself. The directive is the operator's to
    /// write and theirs to take out (afkd never edits their config), so the refusal names
    /// the file, the line, and the target exactly as they wrote it.
    #[error(
        "plugin `{plugin}` ships config fragments the config still includes — {}; take \
         the `include` out first, then try again",
        includes.join(", ")
    )]
    IncludedBy {
        /// The plugin.
        plugin: String,
        /// One sentence per including directive.
        includes: Vec<String>,
    },
    /// A filesystem effect failed. The offending path is carried.
    #[error("{}: {source}", path.display())]
    Io {
        /// The path whose creation, rename or removal failed.
        path: PathBuf,
        /// The underlying I/O fault.
        source: io::Error,
    },
}

/// Install the plugin at `source` — a bare name, a local path, a git URL or a `.tar.gz`
/// URL — into `<config dir>/plugins/<name>` (ADR-0082 §10, §11).
///
/// A **name** is resolved through the published index first (see [`Requested`]); everything
/// else is used exactly as it was typed, and the index is never asked.
///
/// **Never an upgrade.** A plugin already installed under that name is refused, naming
/// `afkd update`; see [`PluginVerbError::AlreadyInstalled`] for why a silent swap is the
/// wrong default here.
///
/// The whole sequence runs in staging and reaches the plugins root by one `rename(2)`, so
/// every failure below leaves nothing behind: the fetch, the manifest peek, the recorded
/// source, the validation against this build's own kind vocabulary, and finally the
/// manifest's declared `build`.
pub fn install_plugin(source: &str) -> Result<InstallReport, PluginVerbError> {
    let config_dir = config_dir().ok_or(PluginVerbError::HomeUnset)?;
    let plugins_root = config_dir.join(PLUGINS_SUBDIR_LEAF);
    // The one place a name becomes a source and an unrecognised word finally fails, before
    // anything is created — and the only place the index is ever read.
    let requested = Requested::from_word(source)?;
    let recorded = requested.recorded.clone();

    let groups = ChildProcessGroups::new();
    let stage = StagingDir::new(&config_dir)?;
    let (root, facts) =
        fetch_and_peek(&requested.source, &stage, &groups).map_err(|err| requested.blame(err))?;

    let live = plugins_root.join(&facts.name);
    if live.exists() {
        return Err(PluginVerbError::AlreadyInstalled {
            name: facts.name,
            path: live,
        });
    }

    let prepared = prepare(
        &root,
        &facts,
        &recorded,
        &stage,
        &plugins_root,
        None,
        &groups,
    )?;
    // A companion's entry point is reserved BEFORE the placing rename: an occupied name is
    // a refusal, and refusing after the rename would leave a plugin placed with no way to
    // run it. A companion with no `exec` never reaches here — `prepare` above ran it
    // through discovery, which refuses that manifest — and the pattern says so rather than
    // unwrapping an `Option` it believes is `Some`.
    let reserved = match (facts.shape, &facts.exec) {
        (Shape::Companion, Some(_)) => Some(reserve_entry_point(&facts, &live)?),
        _ => None,
    };
    mkdir(&plugins_root)?;
    rename(&prepared, &live)?;

    let mut warnings = Vec::new();
    if let (Some(link), Some(exec)) = (&reserved, &facts.exec) {
        link_entry_point(link, exec, &facts.name, &live, &mut warnings)?;
    }
    Ok(InstallReport {
        name: facts.name,
        version: facts.version,
        shape: facts.shape.to_string(),
        source: recorded,
        entry_point: reserved,
        warnings,
    })
}

/// Re-resolve each installed plugin's recorded source and advance it (ADR-0082 §10).
///
/// `Some(name)` advances that one plugin; `None` sweeps **every** installed plugin in
/// `afkd plugins` order. Either way the machinery is the same one-plugin path over a list,
/// so `afkd update linear` on a held `linear` is exactly the refusal the sweep would have
/// recorded for it.
///
/// **Nothing aborts the list.** A held plugin is skipped with its own refusal and a failed
/// one is left exactly as it was, while every other plugin still advances; ADR-0082 §10's
/// guarantee that nothing is half-placed is a *per plugin* one, and each placement is
/// independently atomic. The whole sweep is exit 1 if any plugin was refused or failed
/// ([`UpdateReport::ok`]).
///
/// The only failures that escape as an `Err` are the ones that make the question
/// unanswerable: no anchor, or a name nobody has installed.
pub fn update_plugins(name: Option<&str>) -> Result<UpdateReport, PluginVerbError> {
    let config_dir = config_dir().ok_or(PluginVerbError::HomeUnset)?;
    let plugins_root = config_dir.join(PLUGINS_SUBDIR_LEAF);
    let installed = installed_under(&plugins_root);

    let chosen: Vec<InstalledPlugin> = match name {
        Some(wanted) => vec![find_installed(&installed, wanted)?.clone()],
        None => installed.clone(),
    };

    let groups = ChildProcessGroups::new();
    let (config, warnings) = config_of_record();
    let mut plugins = Vec::with_capacity(chosen.len());
    for entry in &chosen {
        let outcome = advance_one(entry, &plugins_root, &config_dir, config.as_ref(), &groups);
        plugins.push(PluginUpdate {
            name: entry.name.clone(),
            outcome,
        });
    }
    Ok(UpdateReport { plugins, warnings })
}

/// Advance one installed plugin, or say why it did not move. The sweep's unit of work, and
/// the reason a refusal or a fault here never becomes the whole verb's error.
fn advance_one(
    entry: &InstalledPlugin,
    plugins_root: &Path,
    config_dir: &Path,
    config: Option<&afkd_config::Config>,
    groups: &Arc<ChildProcessGroups>,
) -> UpdateOutcome {
    // The refusal comes first: a plugin whose kind a service holds must not even be
    // fetched, let alone built.
    let holders = config_holders(&entry.name, plugins_root, config);
    if !holders.is_empty() {
        return UpdateOutcome::Refused { holders };
    }
    match advance(entry, plugins_root, config_dir, groups) {
        Ok(outcome) => outcome,
        Err(problem) => UpdateOutcome::Failed {
            problem: problem.to_string(),
        },
    }
}

/// The fetch-and-swap half of [`advance_one`], split out so its many `?`s read as one
/// sequence and the sweep keeps its per-plugin isolation in one place.
fn advance(
    entry: &InstalledPlugin,
    plugins_root: &Path,
    config_dir: &Path,
    groups: &Arc<ChildProcessGroups>,
) -> Result<UpdateOutcome, PluginVerbError> {
    let resolved = PluginSource::classify(&entry.source);
    let recorded = resolved.recorded()?;
    let stage = StagingDir::new(config_dir)?;
    let (root, facts) = fetch_and_peek(&resolved, &stage, groups)?;

    // The plugin being advanced is the one whose directory this is. A source that has since
    // renamed itself is a *different* plugin: placing it would write under a name this verb
    // was never asked about, and the swap below would take out whatever is installed there.
    // Checked before the version comparison, so a rename is never mistaken for a no-op.
    if facts.name != entry.name {
        return Err(PluginVerbError::Renamed {
            installed: entry.name.clone(),
            declared: facts.name,
        });
    }

    // "Already current" is decided on the declared version alone, before any build runs
    // and before anything is swapped — so a no-op update costs a fetch and nothing else.
    // The documented consequence: a local checkout edited without a version bump does not
    // advance, and `docs/cli.md` says so rather than leaving it to be discovered.
    if facts.version == entry.version {
        return Ok(UpdateOutcome::AlreadyCurrent {
            version: entry.version.clone(),
        });
    }

    let prepared = prepare(
        &root,
        &facts,
        &recorded,
        &stage,
        plugins_root,
        Some(&entry.name),
        groups,
    )?;

    // The swap: old out, new in. Between the two renames the plugin directory does not
    // exist, which is exactly the guarantee — either the previous plugin or nothing, never
    // a half-written tree. A failed second rename puts the first one back.
    let live = plugins_root.join(&facts.name);
    let reserved = match (facts.shape, &facts.exec) {
        (Shape::Companion, Some(_)) => Some(reserve_entry_point(&facts, &live)?),
        _ => None,
    };
    let trash = stage.trash();
    mkdir(&trash)?;
    let parked = trash.join(&facts.name);
    rename(&live, &parked)?;
    if let Err(err) = fs::rename(&prepared, &live) {
        let _ = fs::rename(&parked, &live);
        return Err(PluginVerbError::Io {
            path: live,
            source: err,
        });
    }

    // The entry point is re-placed rather than left: `exec` may have moved between
    // versions, and a link to the old path would resolve to nothing. The `$PATH` warning is
    // dropped here — the sweep raised it at install time and one line per plugin per update
    // would be noise.
    if let (Some(link), Some(exec)) = (&reserved, &facts.exec) {
        link_entry_point(link, exec, &facts.name, &live, &mut Vec::new())?;
    }
    Ok(UpdateOutcome::Advanced {
        from: entry.version.clone(),
        to: facts.version,
    })
}

/// Remove the installed plugin `name` and the `afkd-<name>` entry point that came with it
/// (ADR-0082 §10).
///
/// Refuses while the config-of-record names one of its kinds, naming the service that
/// holds it — a kind must not vanish out from under a config that still spells it — and,
/// on the same terms, while that config still `include`s files from the plugin's own
/// directory, naming the including file and line.
///
/// The directory is `rename(2)`d into staging and cleared from there, so the plugins root
/// never holds a half-cleared tree.
pub fn uninstall_plugin(name: &str) -> Result<UninstallReport, PluginVerbError> {
    let config_dir = config_dir().ok_or(PluginVerbError::HomeUnset)?;
    let plugins_root = config_dir.join(PLUGINS_SUBDIR_LEAF);
    let installed = installed_under(&plugins_root);
    let entry = find_installed(&installed, name)?.clone();

    let (config, warnings) = config_of_record();
    let holders = config_holders(&entry.name, &plugins_root, config.as_ref());
    if !holders.is_empty() {
        return Err(PluginVerbError::InUse {
            plugin: entry.name,
            holders,
        });
    }

    let live = plugins_root.join(&entry.name);
    // …and the same question for the shape whose payload is config: does anything still
    // `include` this tree? Asked for **every** shape, not only a conf pack — the guarantee
    // ("uninstall never leaves the config unloadable in silence") does not depend on what
    // the manifest calls itself, and a shape branch would buy a weaker promise for more
    // code. A second load of the config-of-record, because `config_at` lowers through the
    // first-`Err` walk and has no outcome to read edges off.
    let includes = match crate::default_config_path() {
        Ok(path) => config_includes(&live, &path),
        // No anchor at all — the plugins root above already failed if one was needed.
        Err(_) => Vec::new(),
    };
    if !includes.is_empty() {
        return Err(PluginVerbError::IncludedBy {
            plugin: entry.name,
            includes,
        });
    }

    // The entry point is **resolved** before the directory moves — the points-inside rule
    // has nothing to check once the tree is gone — but **removed** after, so a rename that
    // fails leaves the plugin and its entry point together rather than half apart.
    let entry_point = our_entry_point(&entry.name, &live);

    let stage = StagingDir::new(&config_dir)?;
    let trash = stage.trash();
    mkdir(&trash)?;
    rename(&live, &trash.join(&entry.name))?;
    if let Some(link) = &entry_point {
        let _ = fs::remove_file(link);
    }

    Ok(UninstallReport {
        name: entry.name,
        entry_point,
        warnings,
    })
}

impl From<FetchFault> for PluginVerbError {
    fn from(fault: FetchFault) -> Self {
        PluginVerbError::Fetch(fault.to_string())
    }
}

/// The staging tree one verb works in: `<config dir>/.plugin-staging/<pid>-<n>/`.
///
/// Three rooms. `work/` is what the fetch produces, under whatever name the source
/// happened to use. `named/<name>/` is that tree renamed under the manifest's own name —
/// the rename is what lets discovery's [`Plugins::load_from`](crate::plugins::Plugins)
/// validate a staged plugin *verbatim*, since it requires the manifest's `name` to be its
/// directory name. `trash/` is where a plugin being replaced or removed is parked, so the
/// plugins root never holds a half-cleared tree.
///
/// [`Drop`] clears the lot. That is the mechanism behind "an interrupted install leaves
/// either the previous plugin or nothing": a refused manifest, a failed fetch, a failed
/// build, an `?` anywhere, and even a panic all unwind through it.
struct StagingDir {
    root: PathBuf,
}

/// Distinguishes two staging trees in one process — the `update` sweep builds one per
/// plugin, and two of them must never share a `work/`.
static STAGE_COUNTER: AtomicUsize = AtomicUsize::new(0);

impl StagingDir {
    fn new(config_dir: &Path) -> Result<Self, PluginVerbError> {
        let root = config_dir.join(STAGING_LEAF).join(format!(
            "{}-{}",
            std::process::id(),
            STAGE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        // A tree left by a process that died between the `rename` and the `Drop` — a
        // SIGKILL, a power cut — is cleared rather than joined.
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
        // Sweep the staging root itself when this was the last tree in it. `remove_dir`
        // refuses a non-empty directory, so a concurrent verb's tree is safe.
        if let Some(parent) = self.root.parent() {
            let _ = fs::remove_dir(parent);
        }
    }
}

/// What `afkd install` was actually asked for: the operator's word, the source it means,
/// and whether the index is what decided that.
///
/// The resolution order lives here and nowhere else (ADR-0082 §11). It is decided from the
/// **string plus one `exists` probe**, never from the network, so every URL and every real
/// path installs with the index unreachable — and a word that was an attempt at a path
/// keeps the path fault rather than being looked up.
struct Requested {
    /// The word as the operator typed it, trimmed. What an index fault has to name.
    word: String,
    /// The source the rest of the install works over.
    source: PluginSource,
    /// What goes into the placed manifest — and so what `update` re-resolves later. For a
    /// name-installed plugin this is the **resolved** URL, which is why `update` never
    /// needs the index again.
    recorded: String,
    /// Whether [`Self::source`] came from the index rather than from the operator.
    via_index: bool,
}

impl Requested {
    /// Decide what `word` names.
    fn from_word(word: &str) -> Result<Self, PluginVerbError> {
        let word = word.trim();
        let direct = PluginSource::classify(word);
        // `recorded` is the whole probe: it canonicalises a path and refuses one that is
        // not a directory, so its `Ok` is exactly "a URL, or a path that is really there".
        match direct.recorded() {
            // The operator's own spelling. Used as typed, with no request made — which is
            // what keeps every URL and path install working while the index is down.
            Ok(recorded) => Ok(Requested {
                word: word.to_string(),
                source: direct,
                recorded,
                via_index: false,
            }),
            // Only a bare name goes to the index. `./nope`, `/srv/nope` and `~/x` keep the
            // fetch layer's sentence, so a mistyped path still reads as a mistyped path.
            Err(fault) if !is_name(word) => Err(fault.into()),
            Err(_) => Self::through_the_index(word),
        }
    }

    /// Resolve a bare `name` through the published index.
    fn through_the_index(name: &str) -> Result<Self, PluginVerbError> {
        let source = PluginSource::classify(&resolve(name)?);
        // Infallible in practice — the index parser refuses an entry whose source is not a
        // URL — but taken through the same door as every other source rather than unwrapped.
        let recorded = source.recorded()?;
        Ok(Requested {
            word: name.to_string(),
            source,
            recorded,
            via_index: true,
        })
    }

    /// Re-word a fetch failure when the **index** chose the source.
    ///
    /// Only a fetch fault is re-worded — a manifest afkd cannot believe, or a build that
    /// failed, is the plugin's own problem and already says so.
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

/// Fetch `source` into staging and read the manifest at the tree's root.
///
/// The peek is deliberately early and cheap: the name it yields is what decides whether
/// the plugin is already installed, and refusing there costs no build and no swap.
fn fetch_and_peek(
    source: &PluginSource,
    stage: &StagingDir,
    groups: &Arc<ChildProcessGroups>,
) -> Result<(PathBuf, ManifestFacts), PluginVerbError> {
    let work = stage.work();
    mkdir(&work)?;
    let root = fetch_into(source, &work, groups)?;
    let manifest_path = root.join(MANIFEST_FILENAME);
    if !manifest_path.is_file() {
        return Err(PluginVerbError::Manifest {
            path: manifest_path,
            problem: "the fetched tree holds no plugin manifest at its root".to_string(),
        });
    }
    let facts = manifest_facts(&manifest_path).map_err(|problem| PluginVerbError::Manifest {
        path: manifest_path,
        problem,
    })?;
    Ok((root, facts))
}

/// Everything between the peek and the placement: name the staged tree, record the source
/// it came from, validate it, and run its declared build. Returns the directory to place.
///
/// **Validation runs before the build**, which is the one place this departs from the
/// obvious order. A manifest afkd is going to refuse anyway must not first get a
/// stranger's build line run on this host — and discovery deliberately does not check that
/// `exec` exists (ADR-0082 §8), so nothing about validating first depends on the build
/// having happened.
fn prepare(
    root: &Path,
    facts: &ManifestFacts,
    recorded: &str,
    stage: &StagingDir,
    plugins_root: &Path,
    replacing: Option<&str>,
    groups: &Arc<ChildProcessGroups>,
) -> Result<PathBuf, PluginVerbError> {
    let named = stage.named();
    mkdir(&named)?;
    let staged = named.join(&facts.name);
    rename(root, &staged)?;

    record_source(&staged.join(MANIFEST_FILENAME), facts, recorded)?;
    validate_staged(&named, &staged, facts, plugins_root, replacing)?;

    // No `build` line ⇒ nothing is compiled and nothing about a toolchain is even looked
    // at, so a scripting plugin installs on a host with no compiler (ADR-0082 §10).
    if let Some(line) = &facts.build {
        run_build(line, &staged, groups, BUILD_TIMEOUT)?;
    }
    Ok(staged)
}

/// Hold the staged plugin against the rules a placed one is held against — discovery's
/// own [`Plugins::load_from`](crate::plugins::Plugins), over the one-entry `named/` root —
/// and against the kinds already-installed plugins provide.
///
/// Going through discovery rather than re-checking by hand is the point: a manifest that
/// installs is a manifest that resolves, because the same code said so.
fn validate_staged(
    named: &Path,
    staged: &Path,
    facts: &ManifestFacts,
    plugins_root: &Path,
    replacing: Option<&str>,
) -> Result<(), PluginVerbError> {
    let manifest_path = staged.join(MANIFEST_FILENAME);
    // `exec` is relative to the plugin's own directory (ADR-0082 §8). Discovery *tolerates*
    // one that climbs out of it — it never runs anything, and deliberately does not
    // canonicalise — but install is what places it, and a companion's entry point would
    // then be a link from the operator's `~/.local/bin` to a file the plugin does not own.
    // Refuse it where the writing happens, for every shape that has one — a conf pack has
    // no path to escape with, and discovery below is what refuses it for declaring any.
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
    let (staged_plugins, faults) = ProviderRegistry::load_plugins_from(named);
    if let Some(fault) = faults.into_iter().next() {
        return Err(match fault {
            afkd_config::ConfigError::PluginManifest { path, problem } => {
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
            problem: "the fetched tree did not resolve to exactly one plugin".to_string(),
        });
    }

    // A kind may be provided by one plugin at a time. `replacing` is the plugin being
    // advanced, whose own kinds are about to be withdrawn — so it never collides with
    // itself.
    let (installed, _) = ProviderRegistry::load_plugins_from(plugins_root);
    for (role, kinds) in [
        (
            "trigger",
            staged_plugins.trigger_kinds().collect::<Vec<_>>(),
        ),
        ("worker", staged_plugins.worker_kinds().collect::<Vec<_>>()),
    ] {
        for kind in kinds {
            let held = match role {
                "trigger" => installed.trigger(kind),
                _ => installed.worker(kind),
            };
            if let Some(other) = held.filter(|decl| Some(decl.plugin.as_str()) != replacing) {
                return Err(PluginVerbError::KindCollision {
                    role: role.to_string(),
                    kind: kind.to_string(),
                    other: other.plugin.clone(),
                });
            }
        }
    }
    Ok(())
}

/// Rewrite the staged manifest's `source` value — those bytes and no others — to the
/// source that was actually resolved, so `update` can re-resolve it later (ADR-0082 §8).
///
/// A splice rather than a serde round-trip: the workspace's `toml` is taken `parse`+`serde`
/// only and has no writer to round-trip through, and a round-trip would drop the comments,
/// the key order and the unknown fields the manifest schema deliberately tolerates. `source`
/// is a required field, so the span always exists.
fn record_source(
    manifest_path: &Path,
    facts: &ManifestFacts,
    recorded: &str,
) -> Result<(), PluginVerbError> {
    let text = read(manifest_path)?;
    let span = facts.source_span.clone();
    // The span came from parsing this very file moments ago; a mismatch would mean the
    // staging tree changed under us, which is a fault and not something to splice through.
    if span.end > text.len() || !text.is_char_boundary(span.start) {
        return Err(PluginVerbError::Manifest {
            path: manifest_path.to_path_buf(),
            problem: "its `source` could not be rewritten: the file changed while it was \
                      being read"
                .to_string(),
        });
    }
    let mut out = String::with_capacity(text.len() + recorded.len());
    out.push_str(&text[..span.start]);
    out.push_str(&toml_quoted(recorded));
    out.push_str(&text[span.end..]);
    write(manifest_path, &out)
}

/// `value` as a TOML basic string, quotes and all — a path may hold a quote or a backslash,
/// and a manifest afkd wrote that afkd cannot re-read would be the worst possible bug here.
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
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Run the manifest's declared `build` line in the staged plugin's own directory, under
/// `budget`.
///
/// A `build` is a **command line**, so it runs as `/bin/sh -c <line>` — the house spelling
/// for a configured command — through the ADR-0008 §7 chokepoint, which is what puts the
/// whole build in a killable process group. A `make -j` leaves children; ending the group
/// rather than the shell is the difference between a cut-short build and a runaway one.
///
/// `budget` is a parameter rather than [`BUILD_TIMEOUT`] read here, so the expiry branch is
/// testable in milliseconds — the split `readiness.rs`'s own bounded probe makes, for the
/// same reason.
fn run_build(
    line: &str,
    dir: &Path,
    groups: &Arc<ChildProcessGroups>,
    budget: Duration,
) -> Result<(), PluginVerbError> {
    let spec = SpawnSpec::new("/bin/sh")
        .arg("-c")
        .arg(line)
        .current_dir(dir)
        .stdio(SpawnStdio::PipedCapture);
    let token = format!("install-build-{}", std::process::id());
    match wait_bounded(groups, &token, &spec, budget) {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => Err(PluginVerbError::Build {
            command: line.to_string(),
            status: exit_note(&output.status),
            output: captured(&output),
        }),
        Err(Bounded::SpawnFailed(reason)) => Err(PluginVerbError::Build {
            command: line.to_string(),
            status: "it could not be started".to_string(),
            output: reason,
        }),
        Err(Bounded::TimedOut) => Err(PluginVerbError::BuildTimedOut {
            command: line.to_string(),
            seconds: budget,
        }),
    }
}

/// Why a bounded child did not come back with an exit status.
pub(crate) enum Bounded {
    /// The spawn itself failed — the program is absent, or not executable.
    SpawnFailed(String),
    /// It outlived its budget and its whole process group was ended.
    TimedOut,
}

/// Spawn `spec` through the chokepoint and wait at most `budget`, reaping it on a thread so
/// the wait can be bounded; on expiry, end the whole group and return [`Bounded::TimedOut`].
///
/// The helper both of this verb family's children share — the `git clone` and the declared
/// build. It is **re-stated rather than shared** with `afkd_system`'s own bounded probe:
/// that one is a private `fn` behind a `pub(crate)` constant and is shaped for a probe,
/// folding every exit status into "ran" and returning stdout alone, where an install needs
/// the status (a non-zero build is a fault) and the output (the fault's body). The
/// duplicated part is the `recv_timeout` plumbing; the part that genuinely must not be
/// duplicated — the spawn — is not.
///
/// The expiry uses [`ProcessGroups::kill_group_now`], **not** the escalation ladder the
/// probe uses. That ladder opens with a polite `SIGINT` and a five-second grace, and a
/// non-interactive shell sets its background children to ignore `SIGINT` — so a runaway
/// build's backgrounded grandchild would get five more seconds to finish the very side
/// effect the bound exists to prevent. A build has nothing to flush and an operator is
/// waiting at a terminal, which is the same argument `kill_group_now`'s own doc makes for
/// the manual force-stop.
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

/// How a child's exit is worded in a fault: its code, or the signal that ended it.
fn exit_note(status: &std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit {code}"),
        (None, Some(signal)) => format!("signal {signal}"),
        (None, None) => "no status".to_string(),
    }
}

/// Everything a build wrote, stdout then stderr, kept multi-line: a compiler's diagnostic
/// is the thing an operator has to read, and folding it onto one line would destroy it.
fn captured(output: &Output) -> String {
    let joined = [&output.stdout, &output.stderr]
        .into_iter()
        .map(|stream| String::from_utf8_lossy(stream).trim_end().to_string())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    match joined.is_empty() {
        true => "it wrote nothing".to_string(),
        false => joined,
    }
}

/// Check that the `afkd-<name>` entry point a `companion` needs is free, **before** the
/// plugin is placed.
///
/// A name already taken by something that is not this plugin's own link is a refusal, never
/// a clobber: `~/.local/bin` is the operator's directory and afkd installed at most one file
/// in it. Checking before the placing rename is what keeps the refusal from leaving a
/// placed plugin with no way to run it.
fn reserve_entry_point(
    facts: &ManifestFacts,
    plugin_dir: &Path,
) -> Result<PathBuf, PluginVerbError> {
    let bin = user_bin_dir().ok_or_else(|| PluginVerbError::NoUserBinDir {
        name: facts.name.clone(),
    })?;
    let link = bin.join(format!("{ENTRY_POINT_PREFIX}{}", facts.name));
    let occupied = fs::symlink_metadata(&link).is_ok();
    if occupied && !points_into(&link, plugin_dir) {
        return Err(PluginVerbError::EntryPointTaken { link });
    }
    Ok(link)
}

/// Point `link` at the placed plugin's `exec`, warning when its directory is off `$PATH`.
///
/// A symlink, not a copy: a copy would go stale the moment `update` swaps the tree under
/// it, and the operator would be running the old version with no sign of it.
fn link_entry_point(
    link: &Path,
    exec: &str,
    name: &str,
    plugin_dir: &Path,
    warnings: &mut Vec<String>,
) -> Result<(), PluginVerbError> {
    if let Some(bin) = link.parent() {
        mkdir(bin)?;
        if !on_path(bin) {
            warnings.push(format!(
                "{} is not on $PATH, so `{ENTRY_POINT_PREFIX}{name}` will not resolve until it is",
                bin.display(),
            ));
        }
    }
    // Replaced rather than created: `update` re-places the link because `exec` may have
    // moved between versions, and `reserve_entry_point` has already refused anything here
    // that is not ours.
    let _ = fs::remove_file(link);
    symlink(plugin_dir.join(exec), link).map_err(|source| PluginVerbError::Io {
        path: link.to_path_buf(),
        source,
    })
}

/// The `afkd-<name>` entry point that belongs to the plugin at `plugin_dir` — `None` when
/// the name is free, or is held by something afkd did not put there.
///
/// The containment rule is what stops an `uninstall` taking out a stranger's file of the
/// same name, and it is a *read*: the caller removes the link once the plugin itself is
/// gone, so a removal that fails part-way never separates the two.
fn our_entry_point(name: &str, plugin_dir: &Path) -> Option<PathBuf> {
    let link = user_bin_dir()?.join(format!("{ENTRY_POINT_PREFIX}{name}"));
    points_into(&link, plugin_dir).then_some(link)
}

/// Whether `link` is a symlink resolving inside `dir`. A plain file is not — it is a
/// stranger's, whatever its name says.
///
/// A relative link is joined onto the link's own directory and then folded lexically, so
/// `../plugins/web/afkd-web` read from `~/.local/bin` is recognised as the same file an
/// absolute link would name. Lexically rather than through `canonicalize`, because the
/// question is "did afkd put this here", and a link whose target no longer exists — a
/// plugin directory half-removed by a previous interrupted run — still answers it.
fn points_into(link: &Path, dir: &Path) -> bool {
    let Ok(target) = fs::read_link(link) else {
        return false;
    };
    let absolute = match target.is_absolute() {
        true => target,
        false => match link.parent() {
            Some(parent) => parent.join(target),
            None => return false,
        },
    };
    lexically_normal(&absolute).starts_with(lexically_normal(dir))
}

/// Fold `.` and `..` out of a path without touching the filesystem.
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

/// Whether `dir` is one of the directories `$PATH` names, compared as written — the same
/// check `cargo xtask install` makes before it tells an operator where their binary went.
fn on_path(dir: &Path) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|entry| entry == dir)
}

/// The config `update` and `uninstall` check a kind against: the **config-of-record**, the
/// default `<config dir>/afkd.conf` every other client verb resolves.
///
/// No daemon is contacted, and that is sound rather than a race (ADR-0082 §9): a running
/// daemon never rescans, and an armed service keeps its handshaken child until it is
/// restarted, so the question that matters is "is this kind named in the config that will
/// next be loaded".
///
/// An absent config is simply no holders — a fresh host installing its first plugin must
/// not be nagged. A config that exists and does **not** load yields no holders *and* a
/// warning, and the verb proceeds: a refusal derived from a config nobody can read would be
/// unfalsifiable.
fn config_of_record() -> (Option<afkd_config::Config>, Vec<String>) {
    match crate::default_config_path() {
        Ok(path) => config_at(&path),
        // No anchor at all: the verb already failed on the plugins root if it needed one,
        // so there is nothing to warn about here.
        Err(_) => (None, Vec::new()),
    }
}

/// [`config_of_record`] over an explicit path — split out so the warn-rather-than-refuse
/// branch is drivable without moving a process-global environment variable.
fn config_at(path: &Path) -> (Option<afkd_config::Config>, Vec<String>) {
    // An absent config is no holders and no warning: a fresh host installing its first
    // plugin must not be nagged about a file it has not written yet.
    if !path.is_file() {
        return (None, Vec::new());
    }
    match crate::load_returning(path) {
        Ok((config, _)) => (Some(config), Vec::new()),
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
    /// The agent carrying a `worker` kind; `None` for a `trigger`, which a service names
    /// directly.
    via: Option<String>,
}

impl Holder {
    /// The sentence a refusal prints: the kind, then the service that holds it, then — for
    /// a worker — the agent it sits on, because that is the block an operator has to edit.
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

/// Every sentence naming a service that holds one of `plugin`'s kinds, empty when none does.
///
/// The kinds come from the plugin's own declarations rather than from re-parsing the
/// `"trigger linear"` strings `afkd plugins` displays, so the check reads structure and not
/// a rendering. A worker kind sits on an *agent*, so the service that holds it is found
/// through the same reachability walk the reload's staleness model uses — an agent reached
/// only through a `run_workflow` nested inside an `in_sandbox` still counts.
fn config_holders(
    plugin: &str,
    plugins_root: &Path,
    config: Option<&afkd_config::Config>,
) -> Vec<String> {
    let Some(config) = config else {
        return Vec::new();
    };
    let (plugins, _) = ProviderRegistry::load_plugins_from(plugins_root);
    let triggers: Vec<&str> = plugins
        .trigger_declarations()
        .filter(|(_, decl)| decl.plugin == plugin)
        .map(|(kind, _)| kind)
        .collect();
    let workers: Vec<&str> = plugins
        .worker_declarations()
        .filter(|(_, decl)| decl.plugin == plugin)
        .map(|(kind, _)| kind)
        .collect();
    if triggers.is_empty() && workers.is_empty() {
        return Vec::new();
    }

    let mut holders: Vec<Holder> = Vec::new();
    for service in &config.services {
        if triggers.contains(&service.trigger.kind.as_str()) {
            holders.push(Holder {
                service: service.name.clone(),
                role: "trigger",
                kind: service.trigger.kind.clone(),
                via: None,
            });
        }
        if workers.is_empty() {
            continue;
        }
        let mut refs = ReachableRefs::default();
        let mut seen: Vec<&str> = Vec::new();
        for body in [&service.init, &service.on_trigger, &service.cleanup] {
            collect_reachable_refs(body, config, &mut refs, &mut seen);
        }
        for name in &refs.agents {
            let Some(agent) = config.agents.iter().find(|a| &a.name == name) else {
                continue;
            };
            if workers.contains(&agent.worker_kind.as_str()) {
                holders.push(Holder {
                    service: service.name.clone(),
                    role: "worker",
                    kind: agent.worker_kind.clone(),
                    via: Some(agent.name.clone()),
                });
            }
        }
    }
    holders.iter().map(Holder::sentence).collect()
}

/// Every sentence naming an `include` directive that reaches into `plugin_dir`, empty
/// when none does — [`config_holders`]'s sibling for a shape whose payload is config
/// rather than kinds.
///
/// Read off [`LoadOutcome::includes`](afkd_config::LoadOutcome), the *directive* closure
/// of one collecting load, because a read fault is stamped with its **target** and so can
/// never name the file the directive is written in. Asking the config layer the question
/// in the operator's own words — which file, at which line, includes this tree — is also
/// what keeps a second `include` parser out of this crate.
///
/// **Edges, not validity.** The outcome's errors are ignored: a config broken for an
/// unrelated reason still names what it names, and letting a stray fault swallow the
/// refusal would make it silently conditional. An absent config is no sentences, the same
/// rule [`config_at`] follows — a host that has written no config is not nagged about one.
///
/// The reach test is `starts_with` over a lexically-normalised path — the same comparison
/// [`points_into`] makes about a plugin's own directory, so the two agree. A config that
/// reaches the fragments through a symlinked path therefore resolves to a different prefix
/// and is missed, exactly as an entry point does; chasing symlinks here would make the two
/// disagree.
fn config_includes(plugin_dir: &Path, config_path: &Path) -> Vec<String> {
    if !config_path.is_file() {
        return Vec::new();
    }
    let outcome = afkd_config::ConfigLoader::builder()
        .root(config_path.to_path_buf())
        .load_collecting();
    let reach = afkd_config::normalize(plugin_dir);
    outcome
        .includes
        .iter()
        .filter(|edge| afkd_config::normalize(&edge.resolved).starts_with(&reach))
        .map(|edge| {
            format!(
                "`{}:{}` includes `{}`",
                edge.file.display(),
                edge.line,
                edge.target
            )
        })
        .collect()
}

/// The plugins installed under `root`, faults and all — a broken sibling manifest is not
/// this verb's business, and refusing to uninstall a good plugin because a *different* one
/// is broken would be the wrong way round.
fn installed_under(root: &Path) -> Vec<InstalledPlugin> {
    ProviderRegistry::load_plugins_from(root)
        .0
        .installed()
        .to_vec()
}

/// The installed plugin named `name`, or the fault that names the nearest spelling — the
/// "did you mean …?" idiom the config layer already uses for an unknown name.
fn find_installed<'a>(
    installed: &'a [InstalledPlugin],
    name: &str,
) -> Result<&'a InstalledPlugin, PluginVerbError> {
    installed
        .iter()
        .find(|plugin| plugin.name == name)
        .ok_or_else(|| {
            let names: Vec<&str> = installed.iter().map(|p| p.name.as_str()).collect();
            PluginVerbError::NotInstalled {
                name: name.to_string(),
                hint: nearest_keyword(name, &names),
            }
        })
}

/// `create_dir_all`, with the offending path in the fault.
fn mkdir(path: &Path) -> Result<(), PluginVerbError> {
    fs::create_dir_all(path).map_err(|source| PluginVerbError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// `rename`, with the offending path in the fault. The one call that moves a plugin into or
/// out of the plugins root, so it is also the one place atomicity lives.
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
    use crate::plugins::PluginKind;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    /// A realistic provider manifest, written the way a real out-of-tree plugin ships one:
    /// comments, a key order nothing sorts, an unknown top-level field the schema
    /// deliberately tolerates, a duration-typed setting, a host requirement, and a worker
    /// kind beside the trigger. `build` and `shape` are parameters because the cases below
    /// turn exactly those two.
    fn linear_manifest(version: &str, build: Option<&str>, shape: &str) -> String {
        format!(
            r#"# afkd-linear — the Linear board as a trigger.
name = "linear"
version = "{version}"
proto = 1
shape = "{shape}"
# Rewritten by `afkd install` to whatever it actually resolved:
source = "https://github.com/example/afkd-linear"
exec = "afkd-linear"
{build_line}
# A field this afkd does not know. Tolerated on purpose (ADR-0082 §6).
homepage = "https://example.com/afkd-linear"

[[trigger]]
kind = "linear"
settings = ["api_key", "team", "poll_interval", "label"]
required = ["api_key", "team"]
repeatable = ["label"]
durations = ["poll_interval"]
[[trigger.requires]]
executable = "linear-cli"
probe_args = ["--version"]

[[worker]]
kind = "linear-bot"
settings = ["model"]
"#,
            build_line = match build {
                Some(line) => format!("build = \"{line}\"\n"),
                None => String::new(),
            }
        )
    }

    /// Plant a plugin source tree at `<root>/<dir>`: a manifest and a `+x` `exec`, which is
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

    /// Drive the whole staged half of an install over a local fixture — fetch, peek,
    /// prepare — and report the staging root so a test can assert it was cleared.
    ///
    /// No environment is touched: every anchor is a path this fixture owns, which is what
    /// keeps these runnable beside the rest of the crate's parallel tests.
    fn prepare_fixture(
        work_root: &Path,
        fixture: &Path,
        plugins_root: &Path,
    ) -> (StagingDir, Result<PathBuf, PluginVerbError>) {
        let config_dir = work_root.join("config");
        let groups = ChildProcessGroups::new();
        let stage = StagingDir::new(&config_dir).expect("staging dir");
        let source = PluginSource::Path(fixture.to_path_buf());
        let out = (|| {
            let recorded = source.recorded()?;
            let (tree, facts) = fetch_and_peek(&source, &stage, &groups)?;
            prepare(
                &tree,
                &facts,
                &recorded,
                &stage,
                plugins_root,
                None,
                &groups,
            )
        })();
        // The staging dir is handed BACK rather than dropped here: a successful prepare
        // lives inside it, and dropping it would delete the very tree under assertion.
        (stage, out)
    }

    /// Drop `stage` and report the root it cleared, so an assertion about the clearance
    /// reads as one line.
    fn cleared(stage: StagingDir) -> PathBuf {
        let root = stage.root.clone();
        drop(stage);
        root
    }

    #[test]
    fn a_staged_plugin_is_prepared_with_its_source_recorded() {
        let root = tempfile::tempdir().expect("tempdir");
        let fixture = plant_source(
            root.path(),
            "checkout",
            &linear_manifest("0.3.1", None, "provider"),
        );
        let plugins_root = root.path().join("config").join("plugins");

        let (stage, prepared) = prepare_fixture(root.path(), &fixture, &plugins_root);
        let prepared = prepared.expect("a good plugin prepares");

        // The prepared tree is named for the manifest, not for the source directory —
        // which is what lets discovery validate it verbatim.
        assert_eq!(prepared.file_name().expect("leaf"), "linear");
        let text = fs::read_to_string(prepared.join(MANIFEST_FILENAME)).expect("manifest");
        assert!(
            text.contains(&format!(
                "source = \"{}\"",
                fixture.canonicalize().expect("abs").display()
            )),
            "the resolved source is recorded: {text}"
        );
        // The staging tree outlives `prepare` only as long as its owner does.
        assert!(
            !cleared(stage).exists(),
            "staging is cleared on the happy path too"
        );
    }

    #[test]
    fn the_source_splice_preserves_comments_unknown_fields_and_key_order() {
        // The realistic-input rule: the manifest carries a comment above the spliced key,
        // an unknown top-level field, a `[[trigger]]` table after it, and a multi-byte
        // value — every one of which a serde round-trip through a writer would lose.
        let root = tempfile::tempdir().expect("tempdir");
        let manifest = "# afkd-linear\n\
                        name = \"linear\"\n\
                        # a comment directly above the spliced key\n\
                        source = \"https://github.com/example/afkd-linear\"\n\
                        version = \"0.3.1\"\n\
                        proto = 1\n\
                        shape = \"provider\"\n\
                        exec = \"afkd-linear\"\n\
                        description = \"リニアの板を読む\"\n\
                        \n\
                        [[trigger]]\n\
                        kind = \"linear\"\n";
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
        let (plugins, faults) = ProviderRegistry::load_plugins_from(root);
        assert!(faults.is_empty(), "{faults:?}");
        plugins
            .installed()
            .first()
            .expect("one plugin")
            .source
            .clone()
    }

    #[test]
    fn a_manifest_afkd_cannot_believe_aborts_and_clears_the_stage() {
        // TOML that does not parse,
        // a protocol this build does not speak, and a kind shadowing a built-in.
        let cases: [(&str, &str, &str); 3] = [
            (
                "unparsable",
                "name = \"linear\"\nversion = 0.3.1\nproto = 1\n",
                "TOML parse error",
            ),
            (
                "skewed",
                &linear_manifest("0.3.1", None, "provider").replace("proto = 1", "proto = 2"),
                "plugin protocol 2",
            ),
            (
                "shadowing",
                &linear_manifest("0.3.1", None, "provider")
                    .replace("kind = \"linear\"", "kind = \"interval\""),
                "which is built in",
            ),
        ];
        for (label, manifest, needle) in cases {
            let root = tempfile::tempdir().expect("tempdir");
            let fixture = plant_source(root.path(), label, manifest);
            let plugins_root = root.path().join("config").join("plugins");
            let (stage, out) = prepare_fixture(root.path(), &fixture, &plugins_root);

            let fault = out.expect_err(&format!("{label} must be refused"));
            assert!(
                fault.to_string().contains(needle),
                "{label}: the fault must name the problem — got {fault}"
            );
            assert!(!cleared(stage).exists(), "{label}: staging is cleared");
            assert!(
                !plugins_root.exists(),
                "{label}: nothing reaches the plugins root"
            );
        }
    }

    #[test]
    fn an_exec_that_climbs_out_of_the_plugin_directory_is_refused() {
        // Discovery tolerates it because discovery never runs anything; install *places*
        // it, and for a companion would link the operator's `~/.local/bin` at it.
        let root = tempfile::tempdir().expect("tempdir");
        let plugins_root = root.path().join("config").join("plugins");
        for escape in ["../../../usr/bin/id", "/usr/bin/id", "nested/../../escape"] {
            let fixture = plant_source(
                root.path(),
                &format!("checkout{}", escape.len()),
                &linear_manifest("0.3.1", None, "provider")
                    .replace("exec = \"afkd-linear\"", &format!("exec = \"{escape}\"")),
            );
            let (stage, out) = prepare_fixture(root.path(), &fixture, &plugins_root);
            let fault = out.expect_err(&format!("{escape:?} must be refused"));
            assert!(
                fault
                    .to_string()
                    .contains("outside the plugin's own directory"),
                "{escape:?} ⇒ {fault}"
            );
            assert!(!cleared(stage).exists());
        }

        // The negative control: an `exec` one directory DOWN is ordinary and installs.
        let fixture = plant_source(
            root.path(),
            "nested",
            &linear_manifest("0.3.1", None, "provider")
                .replace("exec = \"afkd-linear\"", "exec = \"bin/afkd-linear\""),
        );
        let (stage, out) = prepare_fixture(root.path(), &fixture, &plugins_root);
        out.expect("a nested exec is fine");
        drop(stage);
    }

    #[test]
    fn a_kind_another_installed_plugin_provides_is_refused() {
        let root = tempfile::tempdir().expect("tempdir");
        // An already-installed plugin under a different name providing the same kind.
        let plugins_root = root.path().join("config").join("plugins");
        let other = plugins_root.join("linear-legacy");
        fs::create_dir_all(&other).expect("mk");
        fs::write(
            other.join(MANIFEST_FILENAME),
            linear_manifest("0.1.0", None, "provider")
                .replace("name = \"linear\"", "name = \"linear-legacy\""),
        )
        .expect("write");

        let fixture = plant_source(
            root.path(),
            "checkout",
            &linear_manifest("0.3.1", None, "provider"),
        );
        let (stage, out) = prepare_fixture(root.path(), &fixture, &plugins_root);

        let fault = out.expect_err("a colliding kind is refused");
        assert!(
            matches!(fault, PluginVerbError::KindCollision { .. }),
            "{fault}"
        );
        let rendered = fault.to_string();
        assert!(rendered.contains("linear-legacy"), "{rendered}");
        assert!(rendered.contains("trigger kind `linear`"), "{rendered}");
        assert!(!cleared(stage).exists());
        assert!(!plugins_root.join("linear").exists());
    }

    #[test]
    fn a_failing_build_aborts_with_its_own_output_and_clears_the_stage() {
        let root = tempfile::tempdir().expect("tempdir");
        let fixture = plant_source(
            root.path(),
            "checkout",
            &linear_manifest(
                "0.3.1",
                Some("echo compiling; echo 'nope' >&2; exit 7"),
                "provider",
            ),
        );
        let plugins_root = root.path().join("config").join("plugins");
        let (stage, out) = prepare_fixture(root.path(), &fixture, &plugins_root);

        let fault = out.expect_err("a failing build must abort the install");
        let rendered = fault.to_string();
        // The line, the status and BOTH captured streams: an install that says only "the
        // build failed" has thrown away the one thing the operator needs.
        assert!(rendered.contains("echo compiling"), "{rendered}");
        assert!(rendered.contains("exit 7"), "{rendered}");
        assert!(rendered.contains("compiling"), "{rendered}");
        assert!(rendered.contains("nope"), "{rendered}");
        assert!(!cleared(stage).exists(), "staging is cleared");
        assert!(!plugins_root.exists(), "nothing reaches the plugins root");
    }

    #[test]
    fn a_plugin_declaring_no_build_is_prepared_with_no_toolchain_consulted() {
        // The SAME fixture with a build
        // line naming a program that is not there fails, so the pass is not vacuous.
        let root = tempfile::tempdir().expect("tempdir");
        let plugins_root = root.path().join("config").join("plugins");

        let quiet = plant_source(
            root.path(),
            "quiet",
            &linear_manifest("0.3.1", None, "provider"),
        );
        let (stage, out) = prepare_fixture(root.path(), &quiet, &plugins_root);
        let prepared = out.expect("a plugin with no build line prepares");
        let mode = fs::metadata(prepared.join("afkd-linear"))
            .expect("stat exec")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o111,
            0o111,
            "the exec bit survives staging: {mode:o}"
        );
        drop(stage);

        let loud = plant_source(
            root.path(),
            "loud",
            &linear_manifest("0.3.1", Some("afkd-no-such-compiler --release"), "provider"),
        );
        let (stage, out) = prepare_fixture(root.path(), &loud, &plugins_root);
        drop(stage);
        assert!(
            out.is_err(),
            "a declared build that cannot run must fail the install"
        );
    }

    #[test]
    fn wait_bounded_ends_a_child_that_outlives_its_budget() {
        // The bound both children share, driven where it is falsifiable: a parameterised
        // budget of a few hundred milliseconds against a child that would run for a minute.
        let groups = ChildProcessGroups::new();
        let spec = SpawnSpec::new("/bin/sh")
            .arg("-c")
            .arg("sleep 60")
            .stdio(SpawnStdio::PipedCapture);
        let started = Instant::now();
        let out = wait_bounded(
            &groups,
            "install-test-bound",
            &spec,
            Duration::from_millis(200),
        );
        let elapsed = started.elapsed();

        assert!(
            matches!(out, Err(Bounded::TimedOut)),
            "the budget must bite"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "the wait returned in {elapsed:?} — the group kill is not waiting out an \
             escalation ladder"
        );

        // …and the negative control: a child inside its budget comes back with its status
        // and its output, so the bound is not simply always tripping.
        let spec = SpawnSpec::new("/bin/sh")
            .arg("-c")
            .arg("echo ready")
            .stdio(SpawnStdio::PipedCapture);
        let ok = wait_bounded(
            &groups,
            "install-test-bound-ok",
            &spec,
            Duration::from_secs(30),
        )
        .unwrap_or_else(|_| panic!("a prompt child is not bounded out"));
        assert!(ok.status.success());
        assert_eq!(String::from_utf8_lossy(&ok.stdout).trim(), "ready");
    }

    #[test]
    fn a_build_that_hangs_is_ended_with_its_whole_group() {
        // The assertion only a **group** kill can pass: the build line backgrounds a
        // grandchild that would write a marker two seconds from now, then sleeps for a
        // minute. Ending the `/bin/sh` alone would leave the grandchild to write it.
        let root = tempfile::tempdir().expect("tempdir");
        let marker = root.path().join("grandchild.marker");
        let groups = ChildProcessGroups::new();
        let started = Instant::now();
        let fault = run_build(
            "(sleep 2; touch grandchild.marker) & sleep 60",
            root.path(),
            &groups,
            Duration::from_millis(200),
        )
        .expect_err("a hanging build must be cut short");
        let elapsed = started.elapsed();

        assert!(
            matches!(fault, PluginVerbError::BuildTimedOut { .. }),
            "{fault}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "the build returned in {elapsed:?}"
        );
        // Past the grandchild's own two seconds: if the group had survived, the marker
        // would be here by now.
        std::thread::sleep(Duration::from_secs(3));
        assert!(
            !marker.exists(),
            "the backgrounded grandchild outlived the group kill and wrote {}",
            marker.display()
        );
    }

    #[test]
    fn an_entry_point_is_only_dropped_when_it_points_into_the_plugin() {
        let root = tempfile::tempdir().expect("tempdir");
        let plugin = root.path().join("plugins").join("web");
        fs::create_dir_all(&plugin).expect("mk plugin");
        let exec = plugin.join("afkd-web");
        fs::write(&exec, "#!/bin/sh\n").expect("exec");
        let bin = root.path().join("bin");
        fs::create_dir_all(&bin).expect("mk bin");

        // Ours, absolute.
        let mine = bin.join("afkd-web");
        symlink(&exec, &mine).expect("link");
        assert!(points_into(&mine, &plugin));

        // Ours, spelled relatively — the same file, and it must read the same.
        let relative = bin.join("afkd-web-rel");
        symlink(Path::new("../plugins/web/afkd-web"), &relative).expect("link");
        assert!(points_into(&relative, &plugin));

        // A stranger's link of the same name, pointing somewhere else entirely.
        let elsewhere = root.path().join("elsewhere");
        fs::write(&elsewhere, "#!/bin/sh\n").expect("file");
        let theirs = bin.join("afkd-web-other");
        symlink(&elsewhere, &theirs).expect("link");
        assert!(!points_into(&theirs, &plugin));

        // A plain FILE of the right name is not ours, whatever it is called — this is the
        // case that stops `uninstall` taking out a hand-written script.
        let plain = bin.join("afkd-web-plain");
        fs::write(&plain, "#!/bin/sh\necho hand written\n").expect("file");
        assert!(!points_into(&plain, &plugin));

        // And an absent path is nobody's.
        assert!(!points_into(&bin.join("afkd-nothing"), &plugin));
    }

    /// A config whose plugin-provided worker kind is reached only through a `run_workflow`
    /// two levels deep inside an `in_sandbox` — the reachability the naive walk misses —
    /// beside a second service that holds neither kind, as the negative control.
    fn holder_config() -> &'static str {
        r#"
sandbox locked { network none }

agent coder { timeout 30m; worker linear-bot { model "m" } }
agent scribe { timeout 5m; worker claude { model "haiku" } }

workflow deep { run_agent coder { prompt "do the work" } }
workflow outer { run_workflow deep }

service cards {
  trigger linear { api_key "lin_api_abc123"; team "media" }
  run { in_sandbox locked { run_workflow outer } }
}

service quiet {
  trigger none {}
  run { run_agent scribe { prompt "note it" } }
}
"#
    }

    /// Plant `holder_config` and the `linear` plugin under one temp root and read the
    /// holders back.
    fn holders_over(config_body: &str) -> (Vec<String>, Vec<String>) {
        let root = tempfile::tempdir().expect("tempdir");
        let plugins_root = root.path().join("plugins");
        fs::create_dir_all(plugins_root.join("linear")).expect("mk plugin");
        fs::write(
            plugins_root.join("linear").join(MANIFEST_FILENAME),
            linear_manifest("0.3.1", None, "provider"),
        )
        .expect("write manifest");

        let conf = root.path().join("afkd.conf");
        fs::write(&conf, config_body).expect("write config");
        let (config, warnings) = config_at(&conf);
        let holders = config_holders("linear", &plugins_root, config.as_ref());
        (holders, warnings)
    }

    #[test]
    fn holders_names_the_service_for_a_trigger_and_the_service_and_agent_for_a_worker() {
        let (holders, warnings) = holders_over(holder_config());
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            holders,
            vec![
                "trigger linear is held by service cards".to_string(),
                "worker linear-bot is held by service cards (agent coder)".to_string(),
            ],
            "a worker kind reached through a nested run_workflow still names its service"
        );

        let (holders, warnings) = holders_over(
            "agent scribe { timeout 5m; worker claude { model \"haiku\" } }\n\
             service quiet { trigger none {}; run { run_agent scribe { prompt \"note\" } } }\n",
        );
        assert!(holders.is_empty(), "{holders:?}");
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn a_config_of_record_that_does_not_load_warns_rather_than_refusing() {
        // A refusal derived from a config nobody can read would be unfalsifiable, so an
        // unreadable one yields no holders AND a warning naming the file.
        let (holders, warnings) = holders_over("service cards { trigger linear {\n");
        assert!(holders.is_empty(), "an unreadable config holds nothing");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("afkd.conf") && warnings[0].contains("could not be read"),
            "{warnings:?}"
        );

        // An ABSENT config is silent: a fresh host installing its first plugin has no file
        // to complain about.
        let root = tempfile::tempdir().expect("tempdir");
        let (config, warnings) = config_at(&root.path().join("afkd.conf"));
        assert!(config.is_none());
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// A realistic **conf-pack** manifest: no `exec`, no `build`, no kinds.
    fn conf_pack_manifest() -> &'static str {
        r#"# afkd-notes — a working recipe for a note-taking board.
name = "notes"
version = "1.2.0"
proto = 1
shape = "conf-pack"
source = "https://github.com/example/afkd-notes"
"#
    }

    /// Plant a conf pack at `<root>/plugins/notes/` — a manifest and two realistic
    /// fragments, the second defining a service with a multi-byte name — then write every
    /// `(relative path, body)` in `files` under the same root and read back the sentences
    /// [`config_includes`] raises for `<root>/afkd.conf`.
    ///
    /// The root doubles as the config directory, exactly as it does on a real host: the
    /// plugins root and `afkd.conf` both hang off it, which is what makes the documented
    /// **relative** include resolve.
    fn includes_over(files: &[(&str, &str)]) -> (tempfile::TempDir, Vec<String>) {
        let root = tempfile::tempdir().expect("tempdir");
        let pack = root.path().join(PLUGINS_SUBDIR_LEAF).join("notes");
        fs::create_dir_all(&pack).expect("mk the pack");
        fs::write(pack.join(MANIFEST_FILENAME), conf_pack_manifest()).expect("manifest");
        fs::write(
            pack.join("10-agents.conf"),
            "agent 記録 { timeout 5m; worker claude { model \"haiku\" } }\n",
        )
        .expect("fragment");
        fs::write(
            pack.join("20-services.conf"),
            "service 会議ノート {\n  trigger none {}\n  \
             run { run_agent 記録 { prompt \"note it\" } }\n}\n",
        )
        .expect("fragment");
        for (rel, body) in files {
            let path = root.path().join(rel);
            fs::create_dir_all(path.parent().expect("has parent")).expect("mk dir");
            fs::write(&path, body).expect("write");
        }
        let sentences = config_includes(&pack, &root.path().join("afkd.conf"));
        (root, sentences)
    }

    /// The one sentence `includes_over` raised, or a panic naming what it raised instead.
    fn one_sentence(sentences: &[String]) -> &str {
        match sentences {
            [only] => only.as_str(),
            other => panic!("expected exactly one include sentence, got {other:?}"),
        }
    }

    #[test]
    fn an_include_of_a_packs_fragments_names_the_including_file_and_line() {
        // Both documented shapes — a literal fragment and the `*.conf` glob — located at
        // the directive rather than at the fragment, and quoting the target **as written**:
        // that string is what the operator has to find and delete, and for a glob there is
        // no single fragment to name at all.
        for (body, target, line) in [
            (
                "# my afkd config\nconst MODEL opus\n\n\
                 include \"plugins/notes/20-services.conf\"\n",
                "plugins/notes/20-services.conf",
                4,
            ),
            (
                "# my afkd config\nconst MODEL opus\n\n\
                 include \"plugins/notes/*.conf\"\n",
                "plugins/notes/*.conf",
                4,
            ),
        ] {
            let (root, sentences) = includes_over(&[("afkd.conf", body)]);
            assert_eq!(
                one_sentence(&sentences),
                format!(
                    "`{}:{line}` includes `{target}`",
                    root.path().join("afkd.conf").display()
                )
            );
        }
    }

    #[test]
    fn an_include_written_one_level_down_names_that_file_not_the_root_config() {
        // The assertion that separates "names the including file" from "names the
        // fragment": the directive lives in a `conf.d/` drop-in the root config globs, so
        // the sentence must name `conf.d/local.conf` at ITS own line 2 — which a mechanism
        // reading a read fault (stamped with the target) could never say.
        let (root, sentences) = includes_over(&[
            ("afkd.conf", "# my afkd config\ninclude \"conf.d/*.conf\"\n"),
            (
                "conf.d/local.conf",
                "const BOARD \"notes\"\ninclude \"../plugins/notes/*.conf\"\n",
            ),
        ]);
        assert_eq!(
            one_sentence(&sentences),
            format!(
                "`{}:2` includes `../plugins/notes/*.conf`",
                root.path().join("conf.d").join("local.conf").display()
            ),
            "the includer is the drop-in, not the root config that globbed it"
        );
    }

    #[test]
    fn a_config_that_includes_nothing_of_the_pack_raises_nothing() {
        // Three negative controls, so the refusal is not a constant and the reach test is
        // not merely "mentions plugins": an ordinary `conf.d/` drop-in, a SIBLING pack
        // under the same plugins root, and a path that only shares the prefix by spelling.
        let (_root, sentences) = includes_over(&[
            (
                "afkd.conf",
                "include \"conf.d/*.conf\"\n\
                 include \"plugins/other/*.conf\"\n\
                 include \"plugins/notes-archive/10-old.conf\"\n",
            ),
            ("conf.d/10-local.conf", "const MODEL opus\n"),
            (
                "plugins/other/10-agents.conf",
                "agent scribe { worker claude { model \"haiku\" } }\n",
            ),
            ("plugins/notes-archive/10-old.conf", "const ARCHIVED yes\n"),
        ]);
        assert!(sentences.is_empty(), "{sentences:?}");

        // And an ABSENT config is silent: a host that has written none is not nagged about
        // a file it does not have, the same rule `config_at` follows.
        let (_root, sentences) = includes_over(&[]);
        assert!(sentences.is_empty(), "{sentences:?}");
    }

    #[test]
    fn an_include_still_reports_through_an_unrelated_config_fault() {
        // The check reads the directive closure, not validity: a config broken somewhere
        // else still names what it names, and letting a stray fault swallow the refusal
        // would make the guarantee silently conditional.
        let (root, sentences) = includes_over(&[(
            "afkd.conf",
            "service broken { trigger nonesuch {}; run { run_cmd \"true\" } }\n\
             include \"plugins/notes/*.conf\"\n",
        )]);
        assert_eq!(
            one_sentence(&sentences),
            format!(
                "`{}:2` includes `plugins/notes/*.conf`",
                root.path().join("afkd.conf").display()
            )
        );

        // …and so does an include whose target is already gone — the config still spells
        // it, which is the thing an uninstall must not quietly make worse.
        let (root, sentences) = includes_over(&[(
            "afkd.conf",
            "include \"plugins/notes/99-never-shipped.conf\"\n",
        )]);
        assert_eq!(
            one_sentence(&sentences),
            format!(
                "`{}:1` includes `plugins/notes/99-never-shipped.conf`",
                root.path().join("afkd.conf").display()
            )
        );
    }

    #[test]
    fn an_update_report_tallies_and_gates_on_the_whole_sweep() {
        let report = UpdateReport {
            plugins: vec![
                PluginUpdate {
                    name: "linear".into(),
                    outcome: UpdateOutcome::Refused {
                        holders: vec!["trigger linear is held by service cards".into()],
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
            ],
            warnings: Vec::new(),
        };
        assert_eq!(report.tally(), [1, 1, 1, 0]);
        assert!(
            !report.ok(),
            "a sweep in which anything was refused is exit 1, however much else advanced"
        );

        let clean = UpdateReport {
            plugins: report.plugins.iter().skip(1).cloned().collect::<Vec<_>>(),
            warnings: Vec::new(),
        };
        assert_eq!(clean.tally(), [1, 1, 0, 0]);
        assert!(clean.ok());
    }

    #[test]
    fn a_name_that_is_not_installed_names_the_nearest_one() {
        let installed = vec![
            InstalledPlugin {
                name: "linear".into(),
                version: "0.3.1".into(),
                shape: Shape::Provider,
                source: "https://github.com/example/afkd-linear".into(),
                kinds: vec!["trigger linear".into()],
                config: None,
            },
            InstalledPlugin {
                name: "notify".into(),
                version: "1.0.0".into(),
                shape: Shape::Companion,
                source: "/srv/plugins/notify".into(),
                kinds: Vec::new(),
                config: Some(PluginKind::companion_stub("notify")),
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
    }

    #[test]
    fn a_manifest_name_that_is_not_a_directory_name_is_refused() {
        // The name becomes a directory under the plugins root AND the `afkd-<name>` file in
        // `~/.local/bin`, so a separator or a dot-leader in it is a path escape, not a
        // naming preference.
        let root = tempfile::tempdir().expect("tempdir");
        for hostile in ["../escape", "a/b", "", ".hidden", ".", ".."] {
            let path = root.path().join(MANIFEST_FILENAME);
            fs::write(
                &path,
                linear_manifest("0.3.1", None, "provider")
                    .replace("name = \"linear\"", &format!("name = \"{hostile}\"")),
            )
            .expect("write");
            let problem = manifest_facts(&path).expect_err(&format!("{hostile:?} is refused"));
            assert!(
                problem.contains("cannot be a directory name") || problem.contains("empty"),
                "{hostile:?} ⇒ {problem}"
            );
        }
    }
}

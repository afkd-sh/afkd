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
//! **An unscoped plugin is installed under `@local`** (lang-v2 §16.2): a manifest named
//! `inbox` is placed at `plugins/@local/inbox/` and is `@local/inbox` to every verb from
//! then on. A flat `plugins/inbox/` placed before `@local` existed keeps its name and is
//! updated where it is. Two plugins may share a leaf (`@acme/kanban` and `@other/kanban`):
//! nothing here keys on the leaf, and a proto 2 plugin's kinds live in its own namespace.
//!
//! `update` and `uninstall` both read the config-of-record and refuse while a service
//! holds one of the plugin's kinds, naming that service. `install` needs no such check:
//! nothing is installed under that name yet, which is why it refuses an already-installed
//! plugin rather than swapping it silently.

use std::fs;
use std::io;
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
use crate::paths::{anchor_unset, config_dir, Family, PLUGINS_SUBDIR_LEAF};
use crate::pluginindex::{index_url, is_name, resolve, IndexFault};
use crate::plugins::{
    install_name, manifest_facts, same_plugin, InstalledPlugin, ManifestFacts, Shape,
    MANIFEST_FILENAME,
};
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

/// A successful `afkd install`: what was placed, and where it came from.
///
/// Data, not lines — the CLI owns the wording and the stream each part goes to (the
/// [`crate::ValidateCard`] idiom rather than [`crate::PluginsReport`]'s), because a
/// warning and a confirmation do not share a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallReport {
    /// The plugin's install name, which is also its directory under the plugins root: an
    /// unscoped manifest's name under `@local`.
    pub name: String,
    /// The version its manifest declares.
    pub version: String,
    /// What it is — `provider`, `companion` or `conf-pack`.
    pub shape: String,
    /// The source as it was **recorded**: a URL verbatim, a local path canonicalised.
    pub source: String,
}

/// A step of an `afkd install` or `afkd update` as it happens, handed to the caller's
/// observer while the verb is still running.
///
/// Data, not lines, like [`InstallReport`]: the CLI owns the wording, the stream and whether
/// anything is drawn at all. A phase carries **no end event** — the next phase, the report
/// or the error is what ends one. Every event is emitted on the calling thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallProgress {
    /// A bare name is being looked up in the published index at `index` — the URL actually
    /// asked, test override included.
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
        /// The body's length when the server stated one and it is not being decompressed on
        /// the way in; `None` otherwise.
        total: Option<u64>,
    },
    /// Bytes of the tarball body read so far — cumulative, repeated while the body streams
    /// (at most once per 64 KiB) and once more when it ends.
    Downloaded {
        /// The running count.
        bytes: u64,
    },
    /// The manifest's `build` line is running.
    Building {
        /// The line as the manifest declares it.
        command: String,
    },
}

/// A successful `afkd uninstall`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallReport {
    /// The plugin that was removed.
    pub name: String,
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
    /// A file of the config-of-record still `import`s the conf pack — [`Self::IncludedBy`]'s
    /// counterpart under a v2 config, where a pack's files are loaded by the import that
    /// names it. Removing the pack under a live import turns the next load into an
    /// unknown-plugin fault, so the refusal names each importing file and line, which the
    /// operator has to edit (afkd never edits their config).
    #[error(
        "plugin `{plugin}` is a conf pack the config still imports — {}; take the \
         `import` out first, then try again",
        imports.join(", ")
    )]
    ImportedBy {
        /// The plugin.
        plugin: String,
        /// One sentence per importing file and line.
        imports: Vec<String>,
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
/// URL — into `<config dir>/plugins/<name>`, an unscoped `name` as `@local/<name>`
/// (ADR-0082 §10, §11; lang-v2 §16.2).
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
///
/// `progress` sees each step as it starts ([`InstallProgress`]); pass `&|_| {}` to ignore it.
pub fn install_plugin(
    source: &str,
    progress: &dyn Fn(InstallProgress),
) -> Result<InstallReport, PluginVerbError> {
    let config_dir = config_dir().ok_or(PluginVerbError::HomeUnset)?;
    let plugins_root = config_dir.join(PLUGINS_SUBDIR_LEAF);
    // The one place a name becomes a source and an unrecognised word finally fails, before
    // anything is created — and the only place the index is ever read.
    let requested = Requested::from_word(source, progress)?;
    let recorded = requested.recorded.clone();

    let groups = ChildProcessGroups::new();
    let stage = StagingDir::new(&config_dir)?;
    let (root, facts) = fetch_and_peek(&requested.source, &stage, &groups, progress)
        .map_err(|err| requested.blame(err))?;

    let place = install_name(&facts.name);
    let live = plugins_root.join(&place);
    // A flat `plugins/<name>/` from before `@local` is the same plugin: installing beside it
    // would list the one plugin twice, as `name` and `@local/name`.
    let flat = plugins_root.join(&facts.name);
    if let Some(path) = [&live, &flat].into_iter().find(|path| path.exists()) {
        return Err(PluginVerbError::AlreadyInstalled {
            name: match path == &live {
                true => place,
                false => facts.name,
            },
            path: path.clone(),
        });
    }

    let prepared = prepare(
        &root,
        &facts,
        &place,
        &recorded,
        &stage,
        &plugins_root,
        None,
        &groups,
        progress,
    )?;
    mkdir_parent(&live)?;
    rename(&prepared, &live)?;

    // Nothing is placed on `PATH`, for any shape (ADR-0082 §10): a companion is run by the
    // daemon once a `plugin` block names it, which is what keeps the install path from ever
    // being a silent code-execution channel (§12).
    Ok(InstallReport {
        name: place,
        version: facts.version,
        shape: facts.shape.to_string(),
        source: recorded,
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
///
/// `progress` sees each plugin's steps as they start, handed the plugin's name beside the
/// [`InstallProgress`]; a held plugin emits nothing, since it is never fetched.
pub fn update_plugins(
    name: Option<&str>,
    progress: &dyn Fn(&str, InstallProgress),
) -> Result<UpdateReport, PluginVerbError> {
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
        let observe = |event| progress(&entry.name, event);
        let outcome = advance_one(
            entry,
            &plugins_root,
            &config_dir,
            config.as_ref(),
            &groups,
            &observe,
        );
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
    progress: &dyn Fn(InstallProgress),
) -> UpdateOutcome {
    // The refusal comes first: a plugin whose kind a service holds must not even be
    // fetched, let alone built.
    let holders = config_holders(&entry.name, plugins_root, config);
    if !holders.is_empty() {
        return UpdateOutcome::Refused { holders };
    }
    match advance(entry, plugins_root, config_dir, groups, progress) {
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
    progress: &dyn Fn(InstallProgress),
) -> Result<UpdateOutcome, PluginVerbError> {
    let resolved = PluginSource::classify(&entry.source);
    let recorded = resolved.recorded()?;
    let stage = StagingDir::new(config_dir)?;
    let (root, facts) = fetch_and_peek(&resolved, &stage, groups, progress)?;

    // The plugin being advanced is the one whose directory this is. A source that has since
    // renamed itself is a *different* plugin: placing it would write under a name this verb
    // was never asked about, and the swap below would take out whatever is installed there.
    // Checked before the version comparison, so a rename is never mistaken for a no-op.
    // Discovery's own predicate: `@local/x` is still manifest `x`, and a flat `x` stays
    // where it is rather than moving under `@local`.
    if !same_plugin(&entry.name, &facts.name) {
        return Err(PluginVerbError::Renamed {
            installed: entry.name.clone(),
            declared: install_name(&facts.name),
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
        &entry.name,
        &recorded,
        &stage,
        plugins_root,
        Some(&entry.name),
        groups,
        progress,
    )?;

    // The swap: old out, new in. Between the two renames the plugin directory does not
    // exist, which is exactly the guarantee — either the previous plugin or nothing, never
    // a half-written tree. A failed second rename puts the first one back.
    let live = plugins_root.join(&entry.name);
    let parked = stage.trash().join(&entry.name);
    mkdir_parent(&parked)?;
    rename(&live, &parked)?;
    if let Err(err) = fs::rename(&prepared, &live) {
        let _ = fs::rename(&parked, &live);
        return Err(PluginVerbError::Io {
            path: live,
            source: err,
        });
    }

    Ok(UpdateOutcome::Advanced {
        from: entry.version.clone(),
        to: facts.version,
    })
}

/// Remove the installed plugin `name` — its directory under the plugins root, and nothing
/// else (ADR-0082 §10).
///
/// Refuses while the config-of-record names one of its kinds, naming the service that
/// holds it (and, for a worker kind, the agent it sits on) — a kind must not vanish out
/// from under a config that still spells it — and, on the same terms, while that config
/// still `include`s files from the plugin's own directory or, for a conf pack, while one of
/// its files still `import`s it, naming the including or importing file and line.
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
    // …and its v2 spelling, for the shape whose files a v2 config loads by importing it. A
    // conf pack only: the other shapes' imports are not asked about here.
    if entry.shape == Shape::ConfPack {
        let imports = match crate::default_config_path() {
            Ok(path) => config_imports(
                &install_name(&entry.name),
                &path,
                &ProviderRegistry::installed().0,
            ),
            Err(_) => Vec::new(),
        };
        if !imports.is_empty() {
            return Err(PluginVerbError::ImportedBy {
                plugin: entry.name,
                imports,
            });
        }
    }

    let stage = StagingDir::new(&config_dir)?;
    let parked = stage.trash().join(&entry.name);
    mkdir_parent(&parked)?;
    rename(&live, &parked)?;

    // A scope the last plugin just left is litter afkd made, so afkd takes it: the same
    // idiom `StagingDir::drop` sweeps its own root with. `remove_dir` refuses a non-empty
    // directory, so a scope still holding a sibling survives untouched, and a failure for
    // any other reason is ignored rather than failing an uninstall that has already
    // happened.
    if let Some(scope) = live
        .parent()
        .filter(|parent| *parent != plugins_root.as_path())
    {
        let _ = fs::remove_dir(scope);
    }

    // `~/.local/bin` is deliberately not looked in: afkd no longer writes there, so an
    // `afkd-*` file left by a pre-companion install is the operator's to delete
    // (`docs/cli.md` says so).
    Ok(UninstallReport {
        name: entry.name,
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
/// happened to use. `named/<name>/` is that tree renamed under the name it will be placed
/// at — the rename is what lets discovery's [`Plugins::load_from`](crate::plugins::Plugins)
/// validate a staged plugin *verbatim*, since it requires the manifest's `name` to fit its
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
    /// Decide what `word` names. `progress` hears `Resolving` only if the index is asked.
    fn from_word(word: &str, progress: &dyn Fn(InstallProgress)) -> Result<Self, PluginVerbError> {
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
            Err(_) => Self::through_the_index(word, progress),
        }
    }

    /// Resolve a bare `name` through the published index.
    fn through_the_index(
        name: &str,
        progress: &dyn Fn(InstallProgress),
    ) -> Result<Self, PluginVerbError> {
        let index = index_url();
        progress(InstallProgress::Resolving {
            name: name.to_string(),
            index: index.clone(),
        });
        let source = PluginSource::classify(&resolve(&index, name)?);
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
    progress: &dyn Fn(InstallProgress),
) -> Result<(PathBuf, ManifestFacts), PluginVerbError> {
    let work = stage.work();
    mkdir(&work)?;
    let root = fetch_into(source, &work, groups, progress)?;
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

/// Everything between the peek and the placement: name the staged tree `place`, the name
/// it is placed under, record the source it came from, validate it, and run its declared
/// build. Returns the directory to place.
///
/// **Validation runs before the build**, which is the one place this departs from the
/// obvious order. A manifest afkd is going to refuse anyway must not first get a
/// stranger's build line run on this host — and discovery deliberately does not check that
/// `exec` exists (ADR-0082 §8), so nothing about validating first depends on the build
/// having happened.
// The staged tree, its facts, place and source, the two roots, the swap target, the spawn
// chokepoint and the progress observer — each one concern, none a data clump worth a struct.
#[allow(clippy::too_many_arguments)]
fn prepare(
    root: &Path,
    facts: &ManifestFacts,
    place: &str,
    recorded: &str,
    stage: &StagingDir,
    plugins_root: &Path,
    replacing: Option<&str>,
    groups: &Arc<ChildProcessGroups>,
    progress: &dyn Fn(InstallProgress),
) -> Result<PathBuf, PluginVerbError> {
    let named = stage.named();
    let staged = named.join(place);
    mkdir_parent(&staged)?;
    rename(root, &staged)?;

    record_source(&staged.join(MANIFEST_FILENAME), facts, recorded)?;
    validate_staged(&named, &staged, facts, plugins_root, replacing)?;

    // No `build` line ⇒ nothing is compiled and nothing about a toolchain is even looked
    // at, so a scripting plugin installs on a host with no compiler (ADR-0082 §10).
    if let Some(line) = &facts.build {
        progress(InstallProgress::Building {
            command: line.clone(),
        });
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
    // canonicalise — but install is what *places* the tree, so an `exec` resolving outside
    // the plugin's own directory means afkd recorded, and would run, a file the plugin does
    // not own and `uninstall` would not remove.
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
    // Discovery only warns about a `[[value]]`, so a plugin installed before values went
    // still loads; install is where the manifest is first taken in, so it refuses one.
    let ignored = &staged_plugins.installed()[0].ignored_values;
    if !ignored.is_empty() {
        return Err(PluginVerbError::Manifest {
            path: manifest_path,
            problem: crate::plugins::values_refusal(ignored),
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

/// The config `update` and `uninstall` check a kind against: the **config-of-record**, the
/// default `<config dir>/daemon.afkd` (or the v1 `afkd.conf` it falls back to) every other
/// client verb resolves.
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
        // The installed tier, faults and all: a v2 config's plugin imports resolve against
        // it, and a broken neighbour is not this verb's business.
        Ok(path) => config_at(&path, &ProviderRegistry::installed().0),
        // No anchor at all: the verb already failed on the plugins root if it needed one,
        // so there is nothing to warn about here.
        Err(_) => (None, Vec::new()),
    }
}

/// [`config_of_record`] over an explicit path — split out so the warn-rather-than-refuse
/// branch is drivable without moving a process-global environment variable.
fn config_at(
    path: &Path,
    providers: &ProviderRegistry,
) -> (Option<afkd_config::Config>, Vec<String>) {
    // An absent config is no holders and no warning: a fresh host installing its first
    // plugin must not be nagged about a file it has not written yet.
    if !path.is_file() {
        return (None, Vec::new());
    }
    match crate::load_returning(path, providers) {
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
/// Each kind the config names is looked up the way the build looks it up —
/// [`Plugins::trigger`](crate::plugins::Plugins::trigger) and its worker twin, a proto 1
/// kind by its bare name and a proto 2 one as the lowered `<install>.<kind>` — and held when
/// the declaration that answers belongs to `plugin`. So the check reads structure and not
/// the `"trigger linear"` strings `afkd plugins` displays, and a same-named kind under
/// another install is a different kind. The sentence names the manifest's own kind, which
/// no file's `as` alias changes.
///
/// A worker kind sits on an *agent*, so the service that holds it is found through the same
/// reachability walk the reload's staleness model uses — an agent reached only through a
/// `run_workflow` nested inside an `in_sandbox`, or a v2 proc a slot calls, still counts.
fn config_holders(
    plugin: &str,
    plugins_root: &Path,
    config: Option<&afkd_config::Config>,
) -> Vec<String> {
    let Some(config) = config else {
        return Vec::new();
    };
    let (plugins, _) = ProviderRegistry::load_plugins_from(plugins_root);
    // The config's agents on one of the plugin's worker kinds, each with that kind.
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
        let mut seen: Vec<&str> = Vec::new();
        for body in service.bodies() {
            collect_reachable_refs(body, config, &mut refs, &mut seen);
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
/// [`prepare`]'s `exec`-inside-the-plugin refusal makes, so the two agree. A config that
/// reaches the fragments through a symlinked path therefore resolves to a different prefix
/// and is missed; chasing symlinks here would make the two disagree.
fn config_includes(plugin_dir: &Path, config_path: &Path) -> Vec<String> {
    if !config_path.is_file() {
        return Vec::new();
    }
    // Through the one load seam, so a v2 config — which has no includes — names none.
    let (outcome, _) = crate::configload::collecting(config_path, &ProviderRegistry::builtin());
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

/// Every sentence naming a loaded `.afkd` file that imports the conf pack `pack` (its
/// install name, `@scope/name`), empty when none does — [`config_includes`]' sibling for a
/// v2 config, whose files import a pack rather than include its fragments.
///
/// Read off [`LoadOutcome::imports`](afkd_config::LoadOutcome), so an import inside a
/// package file the entry imports — or inside another pack — names that file, not the entry
/// that led there. **Edges, not validity**, for [`config_includes`]' reason, and an absent
/// config is no sentences. A v1 config imports nothing, so it names none.
fn config_imports(pack: &str, config_path: &Path, providers: &ProviderRegistry) -> Vec<String> {
    if !config_path.is_file() {
        return Vec::new();
    }
    let (outcome, _) = crate::configload::collecting(config_path, providers);
    outcome
        .imports
        .iter()
        .filter(|edge| edge.plugin == pack)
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
/// "did you mean …?" idiom the config layer already uses for an unknown name. A bare
/// `inbox` installed as `@local/inbox` names that, which no edit distance would reach.
fn find_installed<'a>(
    installed: &'a [InstalledPlugin],
    name: &str,
) -> Result<&'a InstalledPlugin, PluginVerbError> {
    installed
        .iter()
        .find(|plugin| plugin.name == name)
        .ok_or_else(|| {
            let names: Vec<&str> = installed.iter().map(|p| p.name.as_str()).collect();
            let local = install_name(name);
            PluginVerbError::NotInstalled {
                name: name.to_string(),
                hint: match names.contains(&local.as_str()) {
                    true => Some(local),
                    false => nearest_keyword(name, &names),
                },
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

/// `create_dir_all` over the directory `path` will be created **in** — the one invariant
/// every `rename(2)` below needs: a plugin's parent exists before the plugin is moved into
/// it.
///
/// For a flat name the parent **is** the root, so this degenerates to the `mkdir(root)` it
/// replaces; for `@scope/leaf` it is the scope directory nobody else creates. The
/// `unwrap_or` fallback cannot be taken: every `path` here is a root joined with a name
/// [`is_plugin_name`](crate::plugins::is_plugin_name) has already held to at least one
/// non-empty segment, so it always has a parent. (`expect` is denied by this crate's
/// `clippy::expect_used`.)
fn mkdir_parent(path: &Path) -> Result<(), PluginVerbError> {
    mkdir(path.parent().unwrap_or(path))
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
    use crate::plugins::{PluginKind, Shape};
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
            let (tree, facts) = fetch_and_peek(&source, &stage, &groups, &|_| {})?;
            prepare(
                &tree,
                &facts,
                &install_name(&facts.name),
                &recorded,
                &stage,
                plugins_root,
                None,
                &groups,
                &|_| {},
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
                &linear_manifest("0.3.1", None, "provider").replace("proto = 1", "proto = 3"),
                "plugin protocol 3",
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
        // the tree, and the daemon would then run a file the plugin does not own.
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
    /// holders back. On v1: a proto-1 provider cannot be imported from v2, and the worker
    /// kind is reached through v1's `run_workflow` inside `in_sandbox`.
    fn holders_over(config_body: &str) -> (Vec<String>, Vec<String>) {
        let root = tempfile::tempdir().expect("tempdir");
        let plugins_root = root.path().join("plugins");
        fs::create_dir_all(plugins_root.join("linear")).expect("mk plugin");
        fs::write(
            plugins_root.join("linear").join(MANIFEST_FILENAME),
            linear_manifest("0.3.1", None, "provider"),
        )
        .expect("write manifest");

        let conf = crate::testconfig::v1::write(root.path(), "afkd.conf", config_body);
        let (config, warnings) = config_at(&conf, &ProviderRegistry::builtin());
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
        let (config, warnings) =
            config_at(&root.path().join("afkd.conf"), &ProviderRegistry::builtin());
        assert!(config.is_none());
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// Write every `(relative path, body)` in `files` under a fresh root that doubles as
    /// the config directory, and the registry discovery builds over its `plugins/` — the
    /// path `config_of_record` takes on a real host.
    fn v2_tree(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf, ProviderRegistry) {
        let root = tempfile::tempdir().expect("tempdir");
        for (rel, body) in files {
            let path = root.path().join(rel);
            fs::create_dir_all(path.parent().expect("has parent")).expect("mk dir");
            fs::write(&path, body).expect("write a tree file");
        }
        let plugins_root = root.path().join(PLUGINS_SUBDIR_LEAF);
        let (plugins, faults) = ProviderRegistry::load_plugins_from(&plugins_root);
        assert!(faults.is_empty(), "{faults:?}");
        let entry = root.path().join("daemon.afkd");
        (root, entry, ProviderRegistry::with_plugins(plugins))
    }

    /// A v2 config that holds `@acme/kanban` twice over: `cards` runs on its main trigger
    /// kind, and reaches an agent on its worker kind only through a proc its slot calls.
    /// Beside it, `quiet` sends to a `claude` agent and holds nothing — the control.
    const KANBAN_HOLDING_CONFIG: &str = r#"import "core"; import "core:manual"; import "vendor:claude"

import "@acme/kanban"

fast :: agent(kanban.fast) {
  timeout 30m
  tier    large
}

scribe :: agent(claude) {
  timeout 5m
  model   "haiku"
}

deep :: proc(run: core.Run) {
  fast <- "groom the board — 看板を整理して"
}

cards :: service(kanban) {
  board "https://kanban.example/b/42/看板"

  on_run(run: core.Run, card: kanban.Card) {
    deep(run)
  }
}

quiet :: service(manual) {
  on_run(run: core.Run) {
    scribe <- "記録: note it"
  }
}
"#;

    /// [`KANBAN_HOLDING_CONFIG`]'s control alone: nothing on the plugin's kinds.
    const QUIET_CONFIG: &str = r#"import "core"; import "core:manual"; import "vendor:claude"

scribe :: agent(claude) {
  timeout 5m
  model   "haiku"
}

quiet :: service(manual) {
  on_run(run: core.Run) {
    scribe <- "記録: note it"
  }
}
"#;

    #[test]
    fn holders_under_a_v2_config_name_a_service_on_a_trigger_kind_and_an_agent_reached_through_a_proc(
    ) {
        // Two installs share the leaf `kanban` and every kind name; only the imported one is
        // held, because a v2 kind is keyed by its install (`@acme/kanban.card`).
        let acme = crate::manifest_v2::kanban_fixture("@acme/kanban");
        let other = crate::manifest_v2::kanban_fixture("@other/kanban");
        let (root, entry, providers) = v2_tree(&[
            ("plugins/@acme/kanban/afkd-plugin.toml", &acme),
            ("plugins/@other/kanban/afkd-plugin.toml", &other),
            ("daemon.afkd", KANBAN_HOLDING_CONFIG),
        ]);
        let (config, warnings) = config_at(&entry, &providers);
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
        let (config, warnings) = config_at(&entry, &providers);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(config.is_some(), "the quiet config loads");
        assert!(config_holders("@acme/kanban", &plugins_root, config.as_ref()).is_empty());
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
            "plugins/@local/notes/agents.afkd",
            "import \"vendor:claude\"\n\nscribe :: agent(claude) {\n  timeout 5m\n  \
             model   \"haiku\"\n}\n",
        ),
    ];

    /// A service that sends to the pack's agent — a file that genuinely uses the import.
    const USES_THE_PACK: &str = "standup :: service(manual) {\n  on_run(run: core.Run) {\n    \
                                 notes.scribe <- \"write up the standup — 議事録\"\n  }\n}\n";

    /// Plant [`V2_CONF_PACK`] and `files`, and read back the sentences [`config_imports`]
    /// raises for `@local/notes` against `<root>/daemon.afkd`.
    fn imports_over(files: &[(&str, &str)]) -> (tempfile::TempDir, Vec<String>) {
        let mut all = V2_CONF_PACK.to_vec();
        all.extend_from_slice(files);
        let (root, entry, providers) = v2_tree(&all);
        let sentences = config_imports("@local/notes", &entry, &providers);
        (root, sentences)
    }

    #[test]
    fn an_import_of_a_conf_pack_names_the_importing_file_and_line() {
        let head = "import \"core\"; import \"core:manual\"\n\n";
        // In the entry itself, at line 3.
        let entry = format!("{head}import \"@local/notes\"\n\n{USES_THE_PACK}");
        let (root, sentences) = imports_over(&[("daemon.afkd", &entry)]);
        assert_eq!(
            sentences,
            [format!(
                "`{}:3` imports `@local/notes`",
                root.path().join("daemon.afkd").display()
            )]
        );

        // One package down: the sentence names the package file at ITS line, not the entry
        // whose `import "ops"` led there.
        let ops = format!("{head}\n// 運用 — ops\nimport \"@local/notes\"\n\n{USES_THE_PACK}");
        let (root, sentences) = imports_over(&[
            ("daemon.afkd", &format!("{head}import \"ops\"\n")),
            ("ops/ops.afkd", &ops),
        ]);
        assert_eq!(
            sentences,
            [format!(
                "`{}:5` imports `@local/notes`",
                root.path().join("ops/ops.afkd").display()
            )]
        );

        // The negative controls: a config importing only another plugin, or nothing at all,
        // or no config, names none.
        let kanban = crate::manifest_v2::kanban_fixture("@acme/kanban");
        let other = format!(
            "{head}import \"@acme/kanban\"\n\ncards :: service(kanban) {{\n  board \"b/42\"\n  \
             on_run(run: core.Run, card: kanban.Card) {{\n    $ echo \"#{{card.title}}\"\n  }}\n}}\n"
        );
        let none = format!(
            "{head}noop :: service(manual) {{\n  on_run(run: core.Run) {{\n    $ true\n  }}\n}}\n"
        );
        for files in [
            &[
                ("plugins/@acme/kanban/afkd-plugin.toml", kanban.as_str()),
                ("daemon.afkd", other.as_str()),
            ][..],
            &[("daemon.afkd", none.as_str())][..],
            &[][..],
        ] {
            let (_root, sentences) = imports_over(files);
            assert!(sentences.is_empty(), "{files:?}: {sentences:?}");
        }
    }

    #[test]
    fn an_import_still_reports_through_an_unrelated_config_fault() {
        // Edges, not validity: a config broken elsewhere still imports what it imports.
        let entry = "import \"core\"; import \"core:manual\"\n\nimport \"@local/notes\"\n\n\
                     standup :: service(manual) {\n  on_run(run: core.Run) {\n    \
                     undefined_proc(run)\n  }\n}\n";
        let mut all = V2_CONF_PACK.to_vec();
        all.push(("daemon.afkd", entry));
        let (root, path, providers) = v2_tree(&all);
        let (outcome, _) = crate::configload::collecting(&path, &providers);
        assert!(!outcome.errors.is_empty(), "the config does not load");
        assert_eq!(
            config_imports("@local/notes", &path, &providers),
            [format!(
                "`{}:3` imports `@local/notes`",
                root.path().join("daemon.afkd").display()
            )]
        );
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
    /// **relative** include resolve. On v1: a conf pack's fragments are spliced by v1's
    /// `include`, which v2 has no counterpart of.
    fn includes_over(files: &[(&str, &str)]) -> (tempfile::TempDir, Vec<String>) {
        use crate::testconfig::v1;

        let root = tempfile::tempdir().expect("tempdir");
        let pack = root.path().join(PLUGINS_SUBDIR_LEAF).join("notes");
        fs::create_dir_all(&pack).expect("mk the pack");
        fs::write(pack.join(MANIFEST_FILENAME), conf_pack_manifest()).expect("manifest");
        v1::write(
            &pack,
            "10-agents.conf",
            "agent 記録 { timeout 5m; worker claude { model \"haiku\" } }\n",
        );
        v1::write(
            &pack,
            "20-services.conf",
            "service 会議ノート {\n  trigger none {}\n  \
             run { run_agent 記録 { prompt \"note it\" } }\n}\n",
        );
        for (rel, body) in files {
            let path = root.path().join(rel);
            fs::create_dir_all(path.parent().expect("has parent")).expect("mk dir");
            v1::write(root.path(), rel, body);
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
                proto: 1,
                shape: Shape::Provider,
                source: "https://github.com/example/afkd-linear".into(),
                kinds: vec!["trigger linear".into()],
                skills: Vec::new(),
                config: None,
                dir: PathBuf::from("/srv/plugins/linear"),
                schema: None,
                ignored_values: Vec::new(),
            },
            InstalledPlugin {
                name: "notify".into(),
                version: "1.0.0".into(),
                proto: 1,
                shape: Shape::Companion,
                source: "/srv/plugins/notify".into(),
                kinds: Vec::new(),
                skills: Vec::new(),
                config: Some(PluginKind::companion_stub("notify")),
                dir: PathBuf::from("/srv/plugins/notify"),
                schema: None,
                ignored_values: Vec::new(),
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

    /// Plant a proto 2 `kanban` source tree at `<root>/<dir>`, its manifest declaring
    /// `name` with `edit` applied — how a test makes one rule the thing under test.
    fn plant_kanban(
        root: &Path,
        dir: &str,
        name: &str,
        edit: &dyn Fn(String) -> String,
    ) -> PathBuf {
        plant_source(root, dir, &edit(crate::manifest_v2::kanban_fixture(name)))
    }

    /// The problem a staged install of `fixture` is refused with, asserting it placed
    /// nothing and left no staging tree.
    fn install_refusal(root: &Path, fixture: &Path) -> String {
        let plugins_root = root.join("config").join("plugins");
        let (stage, out) = prepare_fixture(root, fixture, &plugins_root);
        let fault = out.expect_err("the manifest must be refused");
        assert!(!cleared(stage).exists(), "staging is cleared");
        assert!(!plugins_root.exists(), "nothing reaches the plugins root");
        match fault {
            PluginVerbError::Manifest { problem, .. } => problem,
            other => panic!("expected a manifest fault, got {other}"),
        }
    }

    #[test]
    fn install_refuses_a_proto_2_leaf_a_config_cannot_write() {
        let root = tempfile::tempdir().expect("tempdir");
        for (name, expected) in [
            (
                "@acme/kan-ban",
                "has the leaf `kan-ban`, which is not an identifier; a config names a proto 2 \
                 plugin by its leaf, so it matches [A-Za-z_][A-Za-z0-9_]*",
            ),
            (
                "@acme/queue",
                "has the leaf `queue`, which is a reserved word; a config names a proto 2 \
                 plugin by its leaf, so it cannot be one",
            ),
            (
                "sandbox",
                "has the leaf `sandbox`, which is a reserved word; a config names a proto 2 \
                 plugin by its leaf, so it cannot be one",
            ),
            (
                "@acme/len",
                "has the leaf `len`, which is a reserved word; a config names a proto 2 \
                 plugin by its leaf, so it cannot be one",
            ),
        ] {
            let fixture = plant_kanban(root.path(), name, name, &|m| m);
            assert_eq!(install_refusal(root.path(), &fixture), expected, "{name}");
        }
    }

    #[test]
    fn install_refuses_a_reserved_service_key_two_mains_and_a_shared_name() {
        let root = tempfile::tempdir().expect("tempdir");
        let namespace = "a plugin's kinds, actions, withables and handle types share one \
                         namespace";
        // Each case renames one declaration of the fixture: `from` becomes `to`.
        let cases: [(&str, &str, &str, String); 5] = [
            (
                "work_dir",
                "name = \"board\"",
                "name = \"work_dir\"",
                "declares `work_dir` on kind `card`, a key every service has (lang-v2 §12.1); \
                 a trigger kind cannot redeclare it"
                    .to_string(),
            ),
            (
                "on_start",
                "name = \"on_claim\"",
                "name = \"on_start\"",
                "declares `on_start` on kind `card`, a key every service has (lang-v2 §12.1); a \
                 trigger kind cannot redeclare it"
                    .to_string(),
            ),
            (
                "two_mains",
                "name = \"pr\"\n",
                "name = \"pr\"\nmain = true\n",
                "marks both kind `card` and kind `pr` main; a plugin has at most one main kind"
                    .to_string(),
            ),
            (
                "kind_action",
                "name = \"move_to\"",
                "name = \"pr\"",
                format!("declares `pr` as both a kind and an action; {namespace}"),
            ),
            (
                "action_withable",
                "name = \"lock\"",
                "name = \"move_to\"",
                format!("declares `move_to` as both an action and a withable; {namespace}"),
            ),
        ];
        for (label, from, to, expected) in cases {
            let fixture =
                plant_kanban(root.path(), label, "@acme/kanban", &|m| m.replace(from, to));
            let edited = fs::read_to_string(fixture.join(MANIFEST_FILENAME)).expect("read");
            assert_ne!(
                edited,
                crate::manifest_v2::kanban_fixture("@acme/kanban"),
                "{label}: the edit landed"
            );
            assert_eq!(install_refusal(root.path(), &fixture), expected, "{label}");
        }
    }

    /// `[[value]]` tables for each of `names`, of whatever type: a plugin written before
    /// values went declares its own this way.
    fn values(names: &[&str]) -> String {
        names
            .iter()
            .map(|name| format!("\n[[value]]\nname = \"{name}\"\ntype = \"string\"\n"))
            .collect()
    }

    #[test]
    fn a_manifest_declaring_a_value_is_refused_at_install() {
        let root = tempfile::tempdir().expect("tempdir");
        let refusal = "but plugins expose no values; give \"myself\" as an action parameter's \
                       `default`, or as an action that takes no argument";
        for (label, names, expected) in [
            (
                "one",
                &["me"][..],
                format!("declares `[[value]]` `me`, {refusal}"),
            ),
            (
                "two",
                &["me", "bot_ボット"][..],
                format!("declares `[[value]]` `me`, `bot_ボット`, {refusal}"),
            ),
        ] {
            let fixture = plant_kanban(root.path(), label, "@acme/kanban", &|m| m + &values(names));
            assert_eq!(install_refusal(root.path(), &fixture), expected, "{label}");
        }
        // The same plugin without the table installs.
        let plugins_root = root.path().join("config").join("plugins");
        let fixture = plant_kanban(root.path(), "none", "@acme/kanban", &|m| m);
        let (_stage, out) = prepare_fixture(root.path(), &fixture, &plugins_root);
        out.expect("a manifest with no value installs");
    }

    #[test]
    fn an_update_to_a_release_declaring_a_value_is_refused() {
        let root = tempfile::tempdir().expect("tempdir");
        let entry = placed_for_update(root.path(), "@acme/kanban", "@acme/kanban", "@acme/kanban");
        let upstream = root.path().join("upstream").join(MANIFEST_FILENAME);
        let manifest = fs::read_to_string(&upstream).expect("read upstream");
        fs::write(&upstream, manifest + &values(&["me"])).expect("write upstream");
        match advance_placed(root.path(), &entry) {
            Err(PluginVerbError::Manifest { problem, .. }) => assert_eq!(
                problem,
                "declares `[[value]]` `me`, but plugins expose no values; give \"myself\" as \
                 an action parameter's `default`, or as an action that takes no argument"
            ),
            other => panic!("expected a manifest refusal, got {other:?}"),
        }
        assert_eq!(
            placed_version(root.path(), "@acme/kanban"),
            "0.1.0",
            "untouched"
        );
    }

    #[test]
    fn two_plugins_sharing_a_leaf_both_install_and_a_proto_1_hyphen_still_does() {
        // No leaf-uniqueness rule: a proto 2 plugin's kinds live in its own namespace, so
        // `@acme/kanban` and `@other/kanban` install side by side, same kinds and all.
        let root = tempfile::tempdir().expect("tempdir");
        let plugins_root = root.path().join("config").join("plugins");
        for name in ["@acme/kanban", "@other/kanban"] {
            let fixture = plant_kanban(root.path(), &name.replace('/', "-"), name, &|m| m);
            let (stage, prepared) = prepare_fixture(root.path(), &fixture, &plugins_root);
            let prepared = prepared.unwrap_or_else(|err| panic!("{name} installs: {err}"));
            let live = plugins_root.join(name);
            mkdir_parent(&live).expect("scope");
            rename(&prepared, &live).expect("place");
            drop(stage);
        }
        let installed: Vec<String> = installed_under(&plugins_root)
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(installed, ["@acme/kanban", "@other/kanban"]);

        // The §16.2 leaf rules are proto 2's: an installed proto 1 plugin with a hyphen in
        // its leaf keeps installing and updating.
        let fixture = plant_source(
            root.path(),
            "web-top",
            &linear_manifest("0.3.1", None, "provider")
                .replace("name = \"linear\"", "name = \"@acme/web-top\""),
        );
        let (_stage, prepared) = prepare_fixture(root.path(), &fixture, &plugins_root);
        prepared.expect("a proto 1 hyphenated leaf installs");
    }

    #[test]
    fn a_release_whose_pre_slot_still_declares_the_run_installs_and_loads() {
        // The tracker releases installed today declare `on_claim` as `(afkd.Run, item)`;
        // until new ones ship, install and discovery read it as `(item)`.
        let root = tempfile::tempdir().expect("tempdir");
        let plugins_root = root.path().join("config").join("plugins");
        let fixture = plant_kanban(root.path(), "released", "@acme/kanban", &|m| {
            m.replace(
                "  param = [ { name = \"card\", type = \"Card\" } ]\n",
                "  param = [ { name = \"run\", type = \"afkd.Run\" }, { name = \"card\", \
                 type = \"Card\" } ]\n",
            )
        });
        let edited = fs::read_to_string(fixture.join(MANIFEST_FILENAME)).expect("read");
        assert!(edited.contains("{ name = \"run\", type = \"afkd.Run\" }, { name = \"card\""));
        let (stage, prepared) = prepare_fixture(root.path(), &fixture, &plugins_root);
        let prepared = prepared.unwrap_or_else(|err| panic!("the release installs: {err}"));
        let live = plugins_root.join("@acme/kanban");
        mkdir_parent(&live).expect("scope");
        rename(&prepared, &live).expect("place");
        drop(stage);
        let installed: Vec<String> = installed_under(&plugins_root)
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(installed, ["@acme/kanban"]);
    }

    /// Hand-place a proto 2 `kanban` at `<plugins root>/<dir>` declaring `name` at 0.1.0,
    /// its recorded source a checkout at 0.2.0 declaring `upstream` — what `update` meets
    /// on a host that installed it before `@local`, or since.
    fn placed_for_update(root: &Path, dir: &str, name: &str, upstream: &str) -> InstalledPlugin {
        let source = plant_kanban(root, "upstream", upstream, &|m| {
            m.replace("version = \"0.1.0\"", "version = \"0.2.0\"")
        });
        let plugins_root = root.join("config").join("plugins");
        let placed = plugins_root.join(dir);
        fs::create_dir_all(&placed).expect("mk placed");
        let manifest = crate::manifest_v2::kanban_fixture(name).replace(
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
    ) -> Result<UpdateOutcome, PluginVerbError> {
        let plugins_root = root.join("config").join("plugins");
        advance(
            entry,
            &plugins_root,
            &root.join("config"),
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

    #[test]
    fn update_advances_a_flat_plugin_where_it_is() {
        let root = tempfile::tempdir().expect("tempdir");
        let entry = placed_for_update(root.path(), "kanban", "kanban", "kanban");
        assert_eq!(entry.name, "kanban");
        let outcome = advance_placed(root.path(), &entry).expect("a flat plugin advances");
        assert_eq!(
            outcome,
            UpdateOutcome::Advanced {
                from: "0.1.0".into(),
                to: "0.2.0".into()
            }
        );
        assert_eq!(placed_version(root.path(), "kanban"), "0.2.0");
        assert!(
            !root.path().join("config/plugins/@local").exists(),
            "update never moves a flat plugin under `@local`"
        );
    }

    #[test]
    fn update_advances_a_local_plugin_whose_manifest_is_unscoped() {
        let root = tempfile::tempdir().expect("tempdir");
        let entry = placed_for_update(root.path(), "@local/kanban", "kanban", "kanban");
        assert_eq!(entry.name, "@local/kanban");
        let outcome = advance_placed(root.path(), &entry).expect("an @local plugin advances");
        assert_eq!(
            outcome,
            UpdateOutcome::Advanced {
                from: "0.1.0".into(),
                to: "0.2.0".into()
            }
        );
        assert_eq!(placed_version(root.path(), "@local/kanban"), "0.2.0");
        assert!(!root.path().join("config/plugins/kanban").exists());
    }

    #[test]
    fn update_of_a_flat_plugin_whose_source_renamed_itself_is_refused() {
        let root = tempfile::tempdir().expect("tempdir");
        let entry = placed_for_update(root.path(), "kanban", "kanban", "other");
        match advance_placed(root.path(), &entry) {
            Err(PluginVerbError::Renamed {
                installed,
                declared,
            }) => {
                assert_eq!(
                    (installed.as_str(), declared.as_str()),
                    ("kanban", "@local/other")
                );
            }
            other => panic!("expected a rename refusal, got {other:?}"),
        }
        assert_eq!(placed_version(root.path(), "kanban"), "0.1.0", "untouched");
        assert!(!root.path().join("config/plugins/@local").exists());
    }

    #[test]
    fn a_manifest_name_that_is_not_a_plugin_name_is_refused() {
        // The name becomes the path under the plugins root, so a separator outside a
        // scope or a dot-leader in it is a path escape, not a naming preference.
        let root = tempfile::tempdir().expect("tempdir");
        for hostile in [
            "../escape",
            "a/b",
            "",
            ".hidden",
            ".",
            "..",
            "@a/b/c",
            "@scope",
        ] {
            let path = root.path().join(MANIFEST_FILENAME);
            fs::write(
                &path,
                linear_manifest("0.3.1", None, "provider")
                    .replace("name = \"linear\"", &format!("name = \"{hostile}\"")),
            )
            .expect("write");
            let problem = manifest_facts(&path).expect_err(&format!("{hostile:?} is refused"));
            assert!(
                problem.contains("cannot be a plugin's path under the plugins root"),
                "{hostile:?} ⇒ {problem}"
            );
        }
    }
}

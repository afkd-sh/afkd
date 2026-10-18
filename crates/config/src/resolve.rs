//! Include resolution: the [`ConfigLoader`] builder and the include-walk driver.
//!
//! This is the **only** module that drives the [`SourceLoader`] seam. It reads
//! each file, hands its text to the pure [`crate::grammar`], and splices the
//! returned file-local definitions into one merged — but still *unvalidated* —
//! [`RawConfig`], following deferred `include` targets depth-first. It owns the
//! include stack, cycle detection, the include-depth bound, the **once-only** rule
//! (a file reached twice through different paths is spliced once), and the
//! expansion of a **patterned** target against one directory listing; the merged
//! result is handed to [`crate::validate`] for the semantic pass.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::env::{EnvLookup, ProcessEnv};
use crate::error::ConfigError;
use crate::glob::glob_matches;
use crate::grammar::{self, Item};
use crate::lexer::lex;
use crate::loader::{normalize, resolve_include, FsLoader, SourceLoader};
use crate::model::{Config, Step};
use crate::raw::{Located, RawConfig};
use crate::report::{Finding, IncludeEdge, LoadOutcome};
use crate::validate;
use crate::warning::ConfigWarning;

/// Default cap on include nesting depth (a backstop for pathological nesting;
/// genuine cycles are caught precisely by [`ConfigError::IncludeCycle`], the
/// bound itself by [`ConfigError::IncludeTooDeep`]).
const DEFAULT_MAX_DEPTH: usize = 64;

/// Entry point and configuration for loading a [`Config`].
///
/// Construct via [`ConfigLoader::builder`].
pub struct ConfigLoader;

impl ConfigLoader {
    /// Begin configuring a load.
    pub fn builder() -> ConfigLoaderBuilder {
        ConfigLoaderBuilder {
            loader: None,
            root: None,
            max_depth: DEFAULT_MAX_DEPTH,
            env: None,
        }
    }
}

/// Builder for a configuration load, keeping the optional knobs (loader, root
/// path, include depth limit) out of a wide constructor.
pub struct ConfigLoaderBuilder {
    loader: Option<Box<dyn SourceLoader>>,
    root: Option<PathBuf>,
    max_depth: usize,
    env: Option<Box<dyn EnvLookup>>,
}

impl ConfigLoaderBuilder {
    /// Use a custom source loader (e.g. an in-memory map in tests). Defaults to
    /// reading from the filesystem.
    pub fn loader(mut self, loader: impl SourceLoader + 'static) -> Self {
        self.loader = Some(Box::new(loader));
        self
    }

    /// Set the main configuration file path (the root of include resolution).
    pub fn root(mut self, path: impl Into<PathBuf>) -> Self {
        self.root = Some(path.into());
        self
    }

    /// Cap include nesting depth.
    pub fn max_depth(mut self, depth: usize) -> Self {
        self.max_depth = depth;
        self
    }

    /// Resolve `@{env:NAME}` references against `env` instead of the live process
    /// environment (ADR-0056). A `HashMap<String, String>` is an [`EnvLookup`], so
    /// a test can pin a config's meaning to an explicit set of names.
    pub fn env(mut self, env: impl EnvLookup + 'static) -> Self {
        self.env = Some(Box::new(env));
        self
    }

    /// Load and validate the configuration, returning the first fault on error.
    ///
    /// Walks the include graph into one merged unvalidated config, then runs the
    /// semantic validation pass over it. Any non-fatal warnings are dropped — use
    /// [`Self::load_with_warnings`] to receive them.
    pub fn load(self) -> Result<Config, ConfigError> {
        self.run().map(|(cfg, _warnings)| cfg)
    }

    /// Load and validate the configuration, returning the validated [`Config`]
    /// **and** any non-fatal [`ConfigWarning`]s a successful load raised (e.g. a
    /// sandbox widening). Warnings ride only the `Ok` path: a fatal config returns
    /// `Err` and drops them.
    pub fn load_with_warnings(self) -> Result<(Config, Vec<ConfigWarning>), ConfigError> {
        self.run()
    }

    /// The shared walk-then-validate core behind [`Self::load`] and
    /// [`Self::load_with_warnings`]: walk the include graph into one merged
    /// unvalidated config, then run the semantic validation pass over it, yielding
    /// the [`Config`] paired with the warnings that pass drained.
    fn run(self) -> Result<(Config, Vec<ConfigWarning>), ConfigError> {
        let fs = FsLoader;
        let loader: &dyn SourceLoader = match &self.loader {
            Some(boxed) => boxed.as_ref(),
            None => &fs,
        };
        let process_env = ProcessEnv;
        let env: &dyn EnvLookup = match &self.env {
            Some(boxed) => boxed.as_ref(),
            None => &process_env,
        };
        let root = self.root.unwrap_or_else(|| PathBuf::from("afkd.conf"));

        let mut walk = Walk {
            loader,
            max_depth: self.max_depth,
            stack: Vec::new(),
            visited: HashSet::new(),
            raw: RawConfig::default(),
            warnings: Vec::new(),
        };
        walk.parse_file(&root, Origin::Root)?;
        // Expand every top-level `foreach` over the merged tree (ADR-0061 §7) **before**
        // the const pass, so an entry's `@{env:…}`/`@{CONST}` atoms and a body's
        // `@{CONST}` references are resolved once, later, by the single const/env pass —
        // the loop pass substitutes only the loop variables and is otherwise `@`-blind.
        crate::loops::expand(&mut walk.raw)?;
        // Resolve `const` references across the merged tree (ADR-0051) before the
        // semantic pass lowers it — the first-`Err` path returns the first const
        // fault (duplicate → cycle → undefined/not-scalar) before `validate` runs.
        crate::consts::resolve(&mut walk.raw, env)?;
        // The walk raises warnings of its own (an `include` pattern that matched
        // nothing), and they come **first**: parse-phase notes precede semantic ones,
        // the ordering `load_collecting` already states for errors. On any `?` path
        // above they drop with the walk, as `load`'s doc comment documents.
        let mut warnings = walk.warnings;
        let (config, semantic) = validate::validate(walk.raw)?;
        warnings.extend(semantic);
        Ok((config, warnings))
    }

    /// Load the configuration in **collecting** mode: instead of the first fault,
    /// gather every trustworthy one (parse-phase via [`grammar::parse_recovering`],
    /// then semantic-phase via [`validate::validate_collecting`]) into a
    /// [`LoadOutcome`]. This is the entry the `validate` surface drives; [`Self::load`]
    /// / [`Self::load_with_warnings`] (the run path and `doctor`) keep the first-`Err`
    /// walk untouched.
    ///
    /// A **fatal** parse or walk fault (a lost brace balance, `IncludeCycle`,
    /// `IncludeTooDeep`, or an unreadable **main** file) records its one finding, flags
    /// `stopped_early`, and stops the walk — the semantic pass is then skipped, since a
    /// truncated tree is not trustworthy to walk. A missing **include** is recoverable:
    /// its finding is recorded and the rest of the tree is still validated.
    pub fn load_collecting(self) -> LoadOutcome {
        let fs = FsLoader;
        let loader: &dyn SourceLoader = match &self.loader {
            Some(boxed) => boxed.as_ref(),
            None => &fs,
        };
        let process_env = ProcessEnv;
        let env: &dyn EnvLookup = match &self.env {
            Some(boxed) => boxed.as_ref(),
            None => &process_env,
        };
        let root = self.root.unwrap_or_else(|| PathBuf::from("afkd.conf"));

        let mut walk = CollectingWalk {
            loader,
            max_depth: self.max_depth,
            stack: Vec::new(),
            files: Vec::new(),
            raw: RawConfig::default(),
            errors: Vec::new(),
            warnings: Vec::new(),
            includes: Vec::new(),
            stopped_early: false,
        };
        walk.parse_file(&root, Origin::Root);

        // A truncated tree (a fatal bail) is not trustworthy to semantically walk:
        // return the parse findings gathered up to the bail, no config, no warnings.
        // The file list rides along as what the walk *did* read — truthfully partial,
        // never a coverage claim (see `LoadOutcome::files`).
        if walk.stopped_early {
            return LoadOutcome {
                config: None,
                errors: walk.errors,
                warnings: Vec::new(),
                stopped_early: true,
                files: walk.files,
                includes: walk.includes,
                // A v1 file imports nothing.
                imports: Vec::new(),
            };
        }

        // Expand every top-level `foreach` before the const pass (ADR-0061 §7),
        // gathering every loop fault as a `Finding` located at its file. Best-effort:
        // an un-expandable `foreach` is skipped (or an offending entry alone), so the
        // const and semantic passes still run and co-report their own findings.
        walk.errors
            .extend(crate::loops::expand_collecting(&mut walk.raw));
        // Resolve `const` references across the merged tree (ADR-0051), gathering
        // every fault as a `Finding` located at its file. Best-effort: an
        // unresolved reference is left literal so the semantic pass still runs and
        // co-reports its own findings alongside the const ones.
        walk.errors
            .extend(crate::consts::resolve_collecting(&mut walk.raw, env));

        // Append the semantic findings after the parse ones (source order: parse then
        // semantic). The config lowers only when BOTH phases were clean.
        let semantic = validate::validate_collecting(walk.raw);
        let mut errors = walk.errors;
        // The walk's own warnings lead, for the same reason its errors do.
        let mut warnings = walk.warnings;
        let LoadOutcome {
            config: cfg,
            errors: semantic_errors,
            warnings: semantic_warnings,
            stopped_early: _,
            // The file list is the walk's to report; the semantic pass reads no files.
            files: _,
            // And follows no `include`, so it records no edges either.
            includes: _,
            imports: _,
        } = semantic;
        errors.extend(semantic_errors);
        warnings.extend(semantic_warnings);
        let cfg = if errors.is_empty() { cfg } else { None };
        LoadOutcome {
            config: cfg,
            errors,
            warnings,
            stopped_early: false,
            files: walk.files,
            includes: walk.includes,
            // A v1 file imports nothing.
            imports: Vec::new(),
        }
    }
}

/// The collecting counterpart of [`Walk`]: it drives [`grammar::parse_recovering`],
/// wraps each returned parse fault as a [`Finding`] stamped with the file being
/// parsed (correct across `include`s), folds `stopped_early`, and — unlike [`Walk`] —
/// never short-circuits on a recoverable fault. Kept separate from [`Walk`] so the
/// first-`Err` run path stays byte-identical.
struct CollectingWalk<'a> {
    loader: &'a dyn SourceLoader,
    max_depth: usize,
    stack: Vec<PathBuf>,
    /// Every file the walk read, in discovery order, deduplicated by [`normalize`] —
    /// and, by that same key, the **visited** set the once-only rule consults. Separate
    /// from `stack` because that one pops as the walk unwinds (it is the ancestor chain
    /// for cycle detection), so no record of the closure survives it.
    files: Vec<PathBuf>,
    raw: RawConfig,
    errors: Vec<Finding>,
    /// Notes the *walk* raised (a patterned `include` that matched nothing) — the
    /// parse-phase half of [`LoadOutcome::warnings`], carried ahead of the semantic
    /// pass's.
    warnings: Vec<ConfigWarning>,
    /// Every `include` directive followed, recorded where it is resolved rather than
    /// where its target is read — see [`LoadOutcome::includes`].
    includes: Vec<IncludeEdge>,
    stopped_early: bool,
}

impl CollectingWalk<'_> {
    /// Read, lex, and recover-parse the file at `path`, folding its parse findings and
    /// splicing its definitions into the accumulating config. A fatal parse/walk fault
    /// stops the walk (flag set); a missing include is recoverable (recorded, skipped);
    /// an already-spliced file is skipped silently.
    fn parse_file(&mut self, path: &Path, origin: Origin) {
        if self.stopped_early {
            return;
        }
        let key = normalize(path);
        if self.stack.contains(&key) {
            let mut chain = self.stack.clone();
            chain.push(key);
            self.push(path, ConfigError::IncludeCycle { chain });
            self.stopped_early = true; // fatal: the include walk cannot continue
            return;
        }
        if self.stack.len() >= self.max_depth {
            self.push(
                path,
                ConfigError::IncludeTooDeep {
                    path: key,
                    limit: self.max_depth,
                },
            );
            self.stopped_early = true;
            return;
        }
        // Once-only, **after** the two checks above: a file that is both an ancestor and
        // already spliced is a genuine cycle and must report as one, so this gate may
        // never run first. A diamond (spliced, not an ancestor) lands here and is
        // skipped silently — a shared fragment is the ordinary reason to have `include`.
        if self.files.contains(&key) {
            return;
        }

        let Some(text) = self.loader.read(path) else {
            match origin {
                // An unreadable main file is fatal — there is nothing to parse.
                Origin::Root => {
                    self.push(
                        path,
                        ConfigError::ReadMainConfig {
                            path: path.to_path_buf(),
                        },
                    );
                    self.stopped_early = true;
                }
                // A missing include is recoverable: record it and skip that include,
                // keeping the rest of the tree.
                Origin::Include { line } => self.push(
                    path,
                    ConfigError::ReadInclude {
                        path: path.to_path_buf(),
                        line,
                    },
                ),
            }
            return;
        };

        // The read succeeded, so this file is part of the checked closure — and, by the
        // same token, spliced: `files` doubles as the visited set. Every arm that
        // reports a read failure, a cycle, or a depth overrun `return`s above this
        // point, which is what keeps an unread file out of the list and lets a broken
        // include report once per directive rather than be swallowed after the first.
        self.files.push(key.clone());
        self.stack.push(key);
        let tokens = lex(&text);
        let (parsed, errors, stopped) = grammar::parse_recovering(&tokens);
        for error in errors {
            self.push(path, error);
        }
        if stopped {
            self.stopped_early = true;
        }
        self.splice(parsed, path);
        self.stack.pop();
    }

    /// Splice a recover-parsed file's items into the merged config (best-effort): the
    /// collecting counterpart of [`Walk::splice`], recursing into includes via the
    /// collecting [`Self::parse_file`] rather than `?`-propagating.
    fn splice(&mut self, parsed: grammar::ParsedFile, file: &Path) {
        let items = stamp_flat_signals(&mut self.raw, parsed, file);
        for item in items {
            match item {
                Item::Include { target, line } => {
                    if self.stopped_early {
                        break;
                    }
                    match classify_target(file, &target, line) {
                        // Stamped with the **including** file: a bad pattern has no
                        // resolved path of its own, and the includer is where it is
                        // written. Recoverable — the rest of the tree still validates.
                        // No edge either, for the same reason: there is nothing it
                        // resolves to, and the fault already names it.
                        Err(error) => self.push(file, error),
                        Ok(Target::File(resolved)) => {
                            self.record_edge(file, line, &target, &resolved);
                            self.parse_file(&resolved, Origin::Include { line })
                        }
                        Ok(Target::Glob { dir, pattern }) => {
                            self.record_edge(file, line, &target, &dir);
                            self.splice_glob(&dir, &pattern, &target, line, file)
                        }
                    }
                }
                other => stamp_definition(&mut self.raw, other, file),
            }
        }
    }

    /// Expand a patterned `include` and splice each member at the directive's point of
    /// reference: the collecting counterpart of [`Walk::splice_glob`], recording an
    /// unlistable directory as a recoverable finding instead of `?`-propagating it.
    fn splice_glob(&mut self, dir: &Path, pattern: &str, target: &str, line: usize, file: &Path) {
        let Some(members) = expand_glob(self.loader, dir, pattern) else {
            // An unlistable directory is the missing-include fault, stamped with the
            // target path exactly as a missing literal include is — not the empty-match
            // warning, which is about a directory that *was* read.
            self.push(
                dir,
                ConfigError::ReadInclude {
                    path: dir.to_path_buf(),
                    line,
                },
            );
            return;
        };
        if members.is_empty() {
            self.warnings.push(empty_glob_warning(target, line, file));
            return;
        }
        for member in members {
            if self.already_in_play(&member) {
                continue;
            }
            self.parse_file(&member, Origin::Include { line });
        }
    }

    /// Whether an expansion member is already in play — on the include stack, or
    /// already spliced. See [`Walk::already_in_play`] for why such a member is skipped
    /// silently rather than reported.
    fn already_in_play(&self, member: &Path) -> bool {
        let key = normalize(member);
        self.stack.contains(&key) || self.files.contains(&key)
    }

    /// Record the `include` directive at `file:line` — written as `target`, resolving to
    /// `resolved` — on [`LoadOutcome::includes`].
    ///
    /// Recorded here, where the directive is **resolved**, rather than inside
    /// [`Self::parse_file`] where its target is read: that is what makes the list
    /// *directive*-shaped. An include whose target is missing, an include of a file
    /// already spliced, and a glob that matches nothing all record their edge, and every
    /// one of those is a config that still names the tree.
    fn record_edge(&mut self, file: &Path, line: usize, target: &str, resolved: &Path) {
        self.includes.push(IncludeEdge {
            file: file.to_path_buf(),
            line,
            target: target.to_string(),
            resolved: resolved.to_path_buf(),
        });
    }

    /// Record `error` as a [`Finding`] stamped with the file it was found in.
    fn push(&mut self, file: &Path, error: ConfigError) {
        self.errors.push(Finding {
            file: file.to_path_buf(),
            error,
        });
    }
}

/// Why a file is being parsed: the root config, or an `include` from another
/// file (carrying the directive's source line). Selects the read-error variant.
enum Origin {
    /// The main configuration file (the root of include resolution).
    Root,
    /// A file referenced by an `include` directive on the given source line.
    Include {
        /// Line of the `include` directive that referenced this file.
        line: usize,
    },
}

/// State threaded through the (possibly nested) include walk.
struct Walk<'a> {
    loader: &'a dyn SourceLoader,
    max_depth: usize,
    stack: Vec<PathBuf>,
    /// Every file already spliced, keyed by [`normalize`]. The **black** set of a
    /// textbook DFS, to `stack`'s gray one: a file is spliced at most once however it
    /// is reached, while the ancestor chain keeps cycle detection exact.
    visited: HashSet<PathBuf>,
    raw: RawConfig,
    /// Notes the *walk* raised (a patterned `include` that matched nothing), carried
    /// ahead of the semantic pass's warnings on the `Ok` path.
    warnings: Vec<ConfigWarning>,
}

impl Walk<'_> {
    /// Read, lex, and parse the file at `path`, splicing its definitions into
    /// the accumulating config and following its includes. `origin` selects the
    /// read-error variant. An already-spliced file is skipped silently.
    fn parse_file(&mut self, path: &Path, origin: Origin) -> Result<(), ConfigError> {
        let key = normalize(path);
        if self.stack.contains(&key) {
            let mut chain = self.stack.clone();
            chain.push(key);
            return Err(ConfigError::IncludeCycle { chain });
        }
        if self.stack.len() >= self.max_depth {
            return Err(ConfigError::IncludeTooDeep {
                path: key,
                limit: self.max_depth,
            });
        }
        // Once-only, **after** the two checks above: a file that is both an ancestor and
        // already spliced is a genuine cycle and must report as one, so this gate may
        // never run first. A diamond (spliced, not an ancestor) lands here and is
        // skipped silently.
        if self.visited.contains(&key) {
            return Ok(());
        }

        let text = self.loader.read(path).ok_or_else(|| match origin {
            Origin::Root => ConfigError::ReadMainConfig {
                path: path.to_path_buf(),
            },
            Origin::Include { line } => ConfigError::ReadInclude {
                path: path.to_path_buf(),
                line,
            },
        })?;

        // Only a file that actually read is visited, so a broken include still reports
        // once per directive rather than being swallowed after the first.
        self.visited.insert(key.clone());
        self.stack.push(key);
        let tokens = lex(&text);
        let result = grammar::parse(&tokens).and_then(|parsed| self.splice(parsed, path));
        self.stack.pop();
        result
    }

    /// Splice a parsed file's items into the merged config, in source order:
    /// definitions are appended; an `include` is resolved relative to the
    /// referencing file and walked depth-first at its point of reference, a
    /// patterned target expanding to every matching file first.
    fn splice(&mut self, parsed: grammar::ParsedFile, file: &Path) -> Result<(), ConfigError> {
        let items = stamp_flat_signals(&mut self.raw, parsed, file);
        for item in items {
            match item {
                Item::Include { target, line } => match classify_target(file, &target, line)? {
                    Target::File(resolved) => {
                        self.parse_file(&resolved, Origin::Include { line })?
                    }
                    Target::Glob { dir, pattern } => {
                        self.splice_glob(&dir, &pattern, &target, line, file)?
                    }
                },
                other => stamp_definition(&mut self.raw, other, file),
            }
        }
        Ok(())
    }

    /// Expand a patterned `include` and splice each member at the directive's point of
    /// reference, in expansion order. An unlistable directory is the missing-include
    /// fault; a directory that lists but matches nothing is a warning, not a fault.
    fn splice_glob(
        &mut self,
        dir: &Path,
        pattern: &str,
        target: &str,
        line: usize,
        file: &Path,
    ) -> Result<(), ConfigError> {
        let Some(members) = expand_glob(self.loader, dir, pattern) else {
            return Err(ConfigError::ReadInclude {
                path: dir.to_path_buf(),
                line,
            });
        };
        if members.is_empty() {
            self.warnings.push(empty_glob_warning(target, line, file));
            return Ok(());
        }
        for member in members {
            if self.already_in_play(&member) {
                continue;
            }
            self.parse_file(&member, Origin::Include { line })?;
        }
        Ok(())
    }

    /// Whether an expansion member is already in play — on the include stack, or
    /// already spliced.
    ///
    /// Such a member is skipped **silently**, with no cycle fault and no warning: a
    /// cycle diagnostic is for a file the author *named*, while a pattern means
    /// "everything matching that is not already in play". It is what lets a bare
    /// `include "*.conf"` do the obvious thing in the directory that also holds the
    /// including file. An explicitly-named self-include still faults, since it never
    /// reaches here.
    fn already_in_play(&self, member: &Path) -> bool {
        let key = normalize(member);
        self.stack.contains(&key) || self.visited.contains(&key)
    }
}

/// How an `include` target resolves: one named file, or a directory plus a name
/// pattern its entries are matched against.
enum Target {
    /// A literal target: exactly this one file, resolved relative to the includer.
    File(PathBuf),
    /// A patterned target: every non-hidden file in `dir` whose name matches
    /// `pattern`, in byte-ascending name order.
    Glob {
        /// The directory part, resolved relative to the includer exactly as a literal
        /// target is (so `..` and an absolute target behave identically).
        dir: PathBuf,
        /// The final segment, matched against each entry *name*.
        pattern: String,
    },
}

/// Classify the `include` target `target` as written in `file`.
///
/// A target is **patterned** when its final path segment carries a `*` or a `?`; `[`
/// and `]` are literal, since the matcher has no bracket class. A wildcard anywhere in
/// the *directory* part is [`ConfigError::IncludeGlobInDirectory`] — checked
/// unconditionally, so `a*/b.conf` faults rather than falling through to a literal read
/// of a file that cannot exist. A target with no final segment (`""`, `"/"`, `".."`) is
/// never patterned and keeps today's literal behaviour.
fn classify_target(file: &Path, target: &str, line: usize) -> Result<Target, ConfigError> {
    let (dir_part, name) = match target.rfind('/') {
        Some(cut) => (&target[..=cut], &target[cut + 1..]),
        None => ("", target),
    };
    if is_patterned(dir_part) {
        return Err(ConfigError::IncludeGlobInDirectory {
            pattern: target.to_string(),
            line,
        });
    }
    if !is_patterned(name) {
        return Ok(Target::File(resolve_include(file, Path::new(target))));
    }
    // An empty directory part means "beside the includer" — `resolve_include` joins
    // `.` onto the includer's own directory, which normalizes back to it.
    let dir = resolve_include(
        file,
        Path::new(if dir_part.is_empty() { "." } else { dir_part }),
    );
    Ok(Target::Glob {
        dir,
        pattern: name.to_string(),
    })
}

/// Whether `segment` carries a wildcard the matcher would act on.
fn is_patterned(segment: &str) -> bool {
    segment.contains(['*', '?'])
}

/// The paths in `dir` whose entry names match `pattern`, byte-ascending, or `None`
/// when `dir` cannot be listed at all.
///
/// Sorting happens on the raw entry names **before** filtering, so the order is the
/// loader's listing order nowhere and byte order everywhere: `10-x.conf` sorts before
/// `2-x.conf`, the systemd/nginx convention. Hidden entries (a leading `.`) are never
/// produced, for every pattern — a dotted fragment is included by naming it literally.
/// A non-UTF-8 name is dropped too: the matcher is char-based, so such a name can never
/// match a UTF-8 pattern anyway.
fn expand_glob(loader: &dyn SourceLoader, dir: &Path, pattern: &str) -> Option<Vec<PathBuf>> {
    let mut names = loader.list_dir(dir)?;
    names.sort();
    Some(
        names
            .iter()
            .filter_map(|name| {
                let name = name.to_str()?;
                let hidden = name.starts_with('.');
                (!hidden && glob_matches(pattern, name)).then(|| dir.join(name))
            })
            .collect(),
    )
}

/// The note a patterned `include` that matched nothing raises, located at the
/// directive in the file it is written in and quoting the target as written.
fn empty_glob_warning(target: &str, line: usize, file: &Path) -> ConfigWarning {
    ConfigWarning::EmptyIncludeGlob {
        pattern: target.to_string(),
        line,
        file: file.to_path_buf(),
    }
}

/// Stamp the including `file`'s path onto every file-flat signal `parsed` carries —
/// the unknown properties, duplicate blocks, and missing-required blocks the grammar
/// recorded with a `PathBuf::new()` placeholder — and extend `raw` with them,
/// returning the file's items for the caller to splice in source order.
///
/// Shared by both splice paths ([`Walk`] and [`CollectingWalk`]) so the (now larger)
/// stamping cannot drift. Only the `include` recursion differs between the two (one
/// `?`-propagates its first fault, the other is best-effort), so the items loop —
/// interleaving definitions with includes at their reference point — stays per-walk;
/// each non-include item is stamped by the shared [`stamp_definition`].
fn stamp_flat_signals(raw: &mut RawConfig, parsed: grammar::ParsedFile, file: &Path) -> Vec<Item> {
    for mut prop in parsed.unknown_props {
        prop.file = file.to_path_buf();
        raw.unknown_props.push(prop);
    }
    for mut dup in parsed.duplicate_blocks {
        dup.file = file.to_path_buf();
        raw.duplicate_blocks.push(dup);
    }
    for mut mb in parsed.missing_required {
        mb.file = file.to_path_buf();
        raw.missing_required.push(mb);
    }
    parsed.items
}

/// Splice one non-include definition (or directive) into `raw`, stamping the
/// including `file` onto its provenance: every `fail` step's file slot, the service
/// or sandbox's own inline `file`, and the [`Located`] wrapper carrying a workflow /
/// agent / runs_dir directive's origin. Shared by both splice paths; the `Include`
/// arm is handled by the caller (its recursion differs between the two walks).
///
/// Also the re-stamp seam the loop pass ([`crate::loops`]) drives: each definition a
/// `foreach` body expands out is stamped through here, exactly as if hand-written.
pub(crate) fn stamp_definition(raw: &mut RawConfig, item: Item, file: &Path) {
    // The one merged-order tick: **every** top-level item takes the next slot as it is
    // spliced in, so a const's declaration point and a body's reference point are
    // comparable across the whole include graph (ADR-0051 declare-before-use, the
    // ADR-0061 §7 map rule's analog). Includes never reach here (the caller recurses
    // them), so no slot is spent on one.
    let order = raw.directive_order;
    raw.directive_order += 1;
    match item {
        Item::Workflow(mut wf) => {
            stamp_fail_file(&mut wf.steps, file);
            raw.workflows.push(Located {
                file: file.to_path_buf(),
                item: wf,
                order,
            });
        }
        Item::Service(mut svc) => {
            svc.file = file.to_path_buf();
            svc.order = order;
            // Stamp every lifecycle body: `fail` may live in any of them.
            stamp_fail_file(&mut svc.init, file);
            stamp_fail_file(&mut svc.on_trigger, file);
            stamp_fail_file(&mut svc.cleanup, file);
            raw.services.push(*svc);
        }
        Item::Agent(ag) => raw.agents.push(Located {
            file: file.to_path_buf(),
            item: ag,
            order,
        }),
        Item::Sandbox(mut sb) => {
            // Stamp the including file, like the flat signals, so a diagnostic pointing
            // at the sandbox def (the widening warning) renders a usable `path:line`
            // even across includes.
            sb.file = file.to_path_buf();
            sb.order = order;
            raw.sandboxes.push(sb);
        }
        Item::Queue(mut q) => {
            // Stamped like a sandbox: an undefined-reference or duplicate-declaration
            // fault points at the file the lane was actually declared in.
            q.file = file.to_path_buf();
            q.order = order;
            raw.queues.push(q);
        }
        Item::Plugin(mut pb) => {
            // Stamped like a sandbox: an unknown-plugin or duplicate-block fault points
            // at the file the block was actually written in.
            pb.file = file.to_path_buf();
            pb.order = order;
            raw.plugins.push(pb);
        }
        Item::RunsDir(sel) => raw.runs_dirs.push(Located {
            file: file.to_path_buf(),
            item: sel,
            order,
        }),
        Item::Const(c) => raw.consts.push(Located {
            file: file.to_path_buf(),
            item: c,
            order,
        }),
        // A map carries no service body / `fail` step (like a `const`), so no
        // `stamp_fail_file` recursion — just the provenance wrapper and its merged
        // order (the shared counter the loop pass reads to enforce declare-before-use).
        Item::Map(mut m) => {
            m.order = order;
            raw.maps.push(Located {
                file: file.to_path_buf(),
                item: m,
                order,
            });
        }
        // A `foreach` is carried un-stamped for the loop pass ([`crate::loops`]) to
        // expand; it takes the next merged-order slot beside `map` so the two are
        // comparable for the declare-before-use check (ADR-0061 §7).
        Item::ForEach(mut fe) => {
            fe.order = order;
            raw.foreaches.push(Located {
                file: file.to_path_buf(),
                item: fe,
                order,
            });
        }
        Item::Bind(b) => raw.binds.push(Located {
            file: file.to_path_buf(),
            item: b,
            order,
        }),
        Item::Top(t) => raw.tops.push(Located {
            file: file.to_path_buf(),
            item: t,
            order,
        }),
        Item::Keys(k) => raw.keys.push(Located {
            file: file.to_path_buf(),
            item: k,
            order,
        }),
        Item::Include { .. } => {
            unreachable!("includes are spliced by the caller, not stamp_definition")
        }
    }
}

/// Stamp the including `file`'s path onto every [`Step::Fail`] in `steps`,
/// recursing into every body-bearing step (ADR-0039 §C). `splice` runs once per
/// file with that file's path, so a `fail` in an included file is stamped with
/// the **included** file's path — the only place the file identity is available.
fn stamp_fail_file(steps: &mut [Step], file: &Path) {
    for step in steps {
        match step {
            Step::Fail { file: slot, .. } => *slot = Some(file.to_path_buf()),
            // The guard is not walked: every `Guard::Cmd` is built from a
            // `COMMAND_KEYWORDS` leaf (ADR-0038), so it can never hold a `Step::Fail`.
            Step::If {
                body, else_body, ..
            } => {
                stamp_fail_file(body, file);
                stamp_fail_file(else_body, file);
            }
            Step::Repeat { body, .. }
            | Step::InWorktree { body, .. }
            | Step::InSandbox { body, .. }
            | Step::InParallel { body, .. }
            | Step::InEnv { body, .. }
            // A step `foreach` body may hold a `fail`; stamp it at merge so the clones
            // the loop pass makes inherit the file (ADR-0061 §4 / ADR-0039 §C).
            | Step::ForEach { body, .. } => stamp_fail_file(body, file),
            // IR code carries its own file (`Code.file`).
            Step::Code { .. } => {}
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    //! Include-resolution tests: splicing definitions relative to the referencing
    //! file, the structured read-error variants, cycle detection, and the
    //! include-depth bound. The property test confirms resolution terminates on
    //! bounded arbitrary include graphs.

    use proptest::prelude::*;

    use crate::*;

    /// Load a single in-memory main file named `afkd.conf`.
    fn load(src: &str) -> Result<Config, ConfigError> {
        let loader = MemoryLoader::new().with("afkd.conf", src);
        ConfigLoader::builder()
            .loader(loader)
            .root("afkd.conf")
            .load()
    }

    #[test]
    fn include_splices_definitions_relative_to_referencing_file() {
        let loader = MemoryLoader::new()
            .with(
                "cfg/main.conf",
                "include \"agents.conf\"\nworkflow w { run_cmd \"x\" }",
            )
            .with(
                "cfg/agents.conf",
                "agent planner { worker test-worker { model opus } }",
            );
        let cfg = ConfigLoader::builder()
            .loader(loader)
            .root("cfg/main.conf")
            .load()
            .unwrap();
        assert_eq!(cfg.agents.len(), 1);
        assert_eq!(cfg.agents[0].name, "planner");
        assert_eq!(cfg.workflows.len(), 1);
    }

    /// A `fail` in an **included** file is stamped with that included file's path
    /// (and keeps its per-file line), not the root's — the splice runs once per
    /// file with that file's path (ADR-0039 §C).
    #[test]
    fn splice_stamps_fail_with_the_including_file() {
        let loader = MemoryLoader::new()
            .with("main.conf", "include \"sub.conf\"")
            .with("sub.conf", "workflow w {\n  fail \"no plan\"\n}");
        let cfg = ConfigLoader::builder()
            .loader(loader)
            .root("main.conf")
            .load()
            .unwrap();
        match &cfg.workflows[0].steps[0] {
            crate::Step::Fail { reason, line, file } => {
                assert_eq!(reason.as_deref(), Some("no plan"));
                assert_eq!(*line, 2, "the per-file line inside sub.conf");
                assert_eq!(file.as_deref(), Some(std::path::Path::new("sub.conf")));
            }
            other => panic!("expected a stamped fail, got {other:?}"),
        }
    }

    #[test]
    fn splice_stamps_flat_signals_with_the_including_file() {
        // The bug the `file`-stamping seam guards: two services with an unknown
        // service key on the SAME per-file line (line 1) but in DIFFERENT included
        // files must carry different `file`s — the flat per-file line number alone
        // hides which file to edit. `stamp_flat_signals` stamps each recorded signal
        // with its including file. (`UnknownProperty` rides the exact flat-signals
        // loop the retired deprecation records once did.)
        let loader = MemoryLoader::new()
            .with("main.conf", "include \"a.conf\"\ninclude \"b.conf\"\n")
            .with("a.conf", r#"service sa { trigger interval { } frob "x" }"#)
            .with("b.conf", r#"service sb { trigger interval { } frob "x" }"#);
        let outcome = ConfigLoader::builder()
            .loader(loader)
            .root("main.conf")
            .load_collecting();
        let unknowns: Vec<&crate::Finding> = outcome
            .errors
            .iter()
            .filter(|f| matches!(f.error, ConfigError::UnknownProperty { .. }))
            .collect();
        assert_eq!(unknowns.len(), 2, "one per unknown-key occurrence");
        // Same per-file line, different source files — the disambiguation.
        assert_eq!(unknowns[0].error.line(), Some(1));
        assert_eq!(unknowns[1].error.line(), Some(1));
        assert_eq!(unknowns[0].file, std::path::Path::new("a.conf"));
        assert_eq!(unknowns[1].file, std::path::Path::new("b.conf"));
        assert_ne!(unknowns[0].file, unknowns[1].file);
    }

    /// Drive a collecting load over a two-file include graph (`main.conf` includes
    /// `child.conf`), returning the outcome so a test can inspect each finding's file.
    fn collect_include(main: &str, child: &str) -> crate::LoadOutcome {
        let loader = MemoryLoader::new()
            .with("main.conf", main)
            .with("child.conf", child);
        ConfigLoader::builder()
            .loader(loader)
            .root("main.conf")
            .load_collecting()
    }

    /// The first finding matching `pred`, or a panic naming the outcome.
    fn find_error(
        outcome: &crate::LoadOutcome,
        pred: impl Fn(&ConfigError) -> bool,
    ) -> &crate::Finding {
        outcome
            .errors
            .iter()
            .find(|f| pred(&f.error))
            .unwrap_or_else(|| panic!("no matching finding in {:?}", outcome.errors))
    }

    #[test]
    fn a_parse_fault_in_an_included_file_is_located_at_that_file() {
        // A parse-phase fault (an unknown step) inside an included
        // file already attributes correctly — its finding names the included file and
        // the per-file line (each file parses independently), not the main config.
        let outcome = collect_include(
            "include \"child.conf\"\n",
            "workflow w {\n  frobnicate\n  run_cmd \"true\"\n}\n",
        );
        let finding = find_error(&outcome, |e| matches!(e, ConfigError::UnknownStep { .. }));
        assert_eq!(finding.file, std::path::Path::new("child.conf"));
        assert_eq!(
            finding.error.line(),
            Some(2),
            "the per-file line in child.conf"
        );
    }

    #[test]
    fn a_semantic_fault_in_an_included_file_is_located_at_that_file() {
        // A semantic-phase fault (a service with no trigger) inside an
        // included file must name the INCLUDED file and its per-file line — the current
        // tree mis-stamps this with the main config. Raised in `lower_services` over the
        // `RawService`, which carries the origin file.
        let outcome = collect_include(
            "include \"child.conf\"\n",
            "\nservice s { run { run_cmd \"true\" } }\n",
        );
        let finding = find_error(&outcome, |e| {
            matches!(e, ConfigError::ServiceWithoutTrigger { .. })
        });
        assert_eq!(finding.file, std::path::Path::new("child.conf"));
        assert_eq!(
            finding.error.line(),
            Some(2),
            "the per-file line in child.conf"
        );
    }

    #[test]
    fn an_auto_pool_nudge_in_an_included_file_is_located_at_that_file() {
        // The pool-on-a-narrow-lane nudge names the file the service was written in and
        // its header's per-file line, not the root config. The lane lives in the root;
        // the header is line 3 of child.conf, a line the root never reaches.
        let outcome = collect_include(
            "include \"child.conf\"\nqueue lane\n",
            "\n\nservice bosse {\n  instances auto\n  queue lane\n  \
             trigger kanban { pick_from \"x\" }\n  run { run_cmd \"true\" }\n}\n",
        );
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        let nudges: Vec<String> = outcome
            .warnings
            .iter()
            .filter(|w| matches!(w, ConfigWarning::AutoInstancesOnQueue { .. }))
            .map(ConfigWarning::location)
            .collect();
        assert_eq!(nudges, vec!["child.conf:3"], "{:?}", outcome.warnings);
    }

    #[test]
    fn a_service_body_walk_fault_in_an_included_file_is_located_at_that_file() {
        // A fault surfaced by a service-BODY dispatcher
        // (`resolve_step_refs`), not by `lower_services`, is still stamped
        // with the service's origin file — proving the `Located<Service>` batch-wrap
        // threads the file through the body walks, not just the raw-service checks.
        let outcome = collect_include(
            "include \"child.conf\"\n",
            "service s {\n  trigger interval { }\n  \
             run { in_sandbox missingg { run_cmd \"true\" } }\n}\n",
        );
        let finding = find_error(&outcome, |e| {
            matches!(e, ConfigError::UnknownSandbox { .. })
        });
        assert_eq!(finding.file, std::path::Path::new("child.conf"));
    }

    #[test]
    fn a_fault_in_the_main_file_stays_on_the_main_file() {
        // A semantic fault written in the ROOT config is located at the
        // root, not spuriously reattributed — the root-preference case stays correct.
        let outcome = collect_include(
            "service s { run { run_cmd \"true\" } }\ninclude \"child.conf\"\n",
            "workflow w { run_cmd \"true\" }\n",
        );
        let finding = find_error(&outcome, |e| {
            matches!(e, ConfigError::ServiceWithoutTrigger { .. })
        });
        assert_eq!(finding.file, std::path::Path::new("main.conf"));
    }

    /// The walk's checked-file list as plain strings, so a test can pin both its
    /// contents and its discovery order in one `assert_eq!`.
    fn checked(outcome: &crate::LoadOutcome) -> Vec<String> {
        outcome
            .files
            .iter()
            .map(|p| p.display().to_string())
            .collect()
    }

    #[test]
    fn the_collecting_walk_lists_every_file_it_read_in_discovery_order() {
        // The whole include closure — root first, then pre-order DFS — is what the one
        // root-anchored validation actually covered, so it is what the walk records.
        let loader = MemoryLoader::new()
            .with("main.conf", "include \"a.conf\"\ninclude \"b.conf\"\n")
            .with("a.conf", "workflow wa { run_cmd \"true\" }\n")
            .with(
                "b.conf",
                "include \"c.conf\"\nworkflow wb { run_cmd \"true\" }\n",
            )
            .with("c.conf", "workflow wc { run_cmd \"true\" }\n");
        let outcome = ConfigLoader::builder()
            .loader(loader)
            .root("main.conf")
            .load_collecting();
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(
            checked(&outcome),
            ["main.conf", "a.conf", "b.conf", "c.conf"],
            "the root, then each include in the order the walk reached it"
        );
    }

    #[test]
    fn a_file_that_failed_to_read_is_not_listed_as_validated() {
        // A missing include is recoverable: it surfaces as a `ReadInclude` finding and
        // must NOT also be claimed as covered. The rest of the tree still validates.
        let loader = MemoryLoader::new()
            .with(
                "main.conf",
                "include \"missing.conf\"\ninclude \"good.conf\"\n",
            )
            .with("good.conf", "workflow w { run_cmd \"true\" }\n");
        let outcome = ConfigLoader::builder()
            .loader(loader)
            .root("main.conf")
            .load_collecting();
        let finding = find_error(&outcome, |e| matches!(e, ConfigError::ReadInclude { .. }));
        assert_eq!(finding.file, std::path::Path::new("missing.conf"));
        assert_eq!(checked(&outcome), ["main.conf", "good.conf"]);
    }

    #[test]
    fn a_file_included_twice_is_listed_once() {
        // A diamond (`main` → `a`, `b`; both → `leaf`) reaches `leaf` twice, because the
        // cycle `stack` pops as the walk unwinds. `files` doubles as the visited set, so
        // the second reach is skipped outright and the listing keeps first-discovery
        // order.
        let loader = MemoryLoader::new()
            .with("main.conf", "include \"a.conf\"\ninclude \"b.conf\"\n")
            .with("a.conf", "include \"leaf.conf\"\n")
            .with("b.conf", "include \"leaf.conf\"\n")
            .with("leaf.conf", "\n");
        let outcome = ConfigLoader::builder()
            .loader(loader)
            .root("main.conf")
            .load_collecting();
        assert_eq!(
            checked(&outcome),
            ["main.conf", "a.conf", "leaf.conf", "b.conf"]
        );
    }

    #[test]
    fn a_fatal_bail_leaves_the_file_list_partial() {
        // A fatal fault (a lost brace balance) stops the walk mid-closure: `b.conf` is
        // never read even though nothing is wrong with it. The list stays truthful about
        // what WAS read — which is exactly why a `stopped_early` list must never be
        // presented as coverage of the closure.
        let loader = MemoryLoader::new()
            .with("main.conf", "include \"a.conf\"\ninclude \"b.conf\"\n")
            .with("a.conf", "workflow wa {\n  run_cmd \"true\"\n")
            .with("b.conf", "workflow wb { run_cmd \"true\" }\n");
        let outcome = ConfigLoader::builder()
            .loader(loader)
            .root("main.conf")
            .load_collecting();
        assert!(outcome.stopped_early, "the unclosed block is fatal");
        assert_eq!(
            checked(&outcome),
            ["main.conf", "a.conf"],
            "the walk never reached b.conf"
        );
    }

    /// Every recorded edge as `(file, line, target, resolved)`, stringified — the shape
    /// an assertion reads without a page of `IncludeEdge` literals.
    fn edges(outcome: &crate::LoadOutcome) -> Vec<(String, usize, String, String)> {
        outcome
            .includes
            .iter()
            .map(|edge| {
                (
                    edge.file.display().to_string(),
                    edge.line,
                    edge.target.clone(),
                    edge.resolved.display().to_string(),
                )
            })
            .collect()
    }

    #[test]
    fn every_include_directive_is_recorded_at_the_file_it_is_written_in() {
        // The seam a caller asking "does this config reach into that tree?" reads. A
        // `ReadInclude` finding cannot answer it — it is stamped with the *target* — so
        // the edge carries the includer instead, and the nested directive below is what
        // separates the two: its `file` is the fragment, never the root.
        //
        // Realistic rather than `a.conf`/`b.conf`: an absolute config directory, a
        // multi-byte path segment, a `../`-bearing target that must come back lexically
        // normal, and a patterned target beside the two literal ones.
        let loader = MemoryLoader::new()
            .with(
                "/home/ops/.config/afkd/afkd.conf",
                "workflow root_first { break }\n\
                 include \"plugins/メモ/10-agents.conf\"\n\
                 include \"conf.d/*.conf\"\n",
            )
            .with(
                "/home/ops/.config/afkd/plugins/メモ/10-agents.conf",
                "include \"../../shared/tokens.conf\"\nworkflow agents { break }\n",
            )
            .with(
                "/home/ops/.config/afkd/shared/tokens.conf",
                "workflow tokens { break }\n",
            )
            .with(
                "/home/ops/.config/afkd/conf.d/20-services.conf",
                "workflow services { break }\n",
            );
        let outcome = ConfigLoader::builder()
            .loader(loader)
            .root("/home/ops/.config/afkd/afkd.conf")
            .load_collecting();
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(
            edges(&outcome),
            vec![
                (
                    "/home/ops/.config/afkd/afkd.conf".to_string(),
                    2,
                    "plugins/メモ/10-agents.conf".to_string(),
                    "/home/ops/.config/afkd/plugins/メモ/10-agents.conf".to_string(),
                ),
                // Written in the FRAGMENT, at the fragment's own line 1 — the whole
                // reason the edge exists rather than reading a finding.
                (
                    "/home/ops/.config/afkd/plugins/メモ/10-agents.conf".to_string(),
                    1,
                    "../../shared/tokens.conf".to_string(),
                    "/home/ops/.config/afkd/shared/tokens.conf".to_string(),
                ),
                // A patterned target resolves to the DIRECTORY that is scanned, not to
                // the member that happened to match.
                (
                    "/home/ops/.config/afkd/afkd.conf".to_string(),
                    3,
                    "conf.d/*.conf".to_string(),
                    "/home/ops/.config/afkd/conf.d".to_string(),
                ),
            ],
            "depth-first, at each directive's point of reference"
        );
    }

    #[test]
    fn an_include_whose_target_cannot_be_read_still_records_its_edge() {
        // A config that names a file still names it, whether or not the file is there —
        // which is what lets a caller ask about a tree that is about to be removed, or
        // one that already has been. Both shapes: a literal target that is missing, and
        // a patterned one whose directory cannot be listed at all.
        let loader = MemoryLoader::new().with(
            "cfg/afkd.conf",
            "include \"plugins/notes/20-services.conf\"\ninclude \"plugins/notes/*.conf\"\n",
        );
        let outcome = ConfigLoader::builder()
            .loader(loader)
            .root("cfg/afkd.conf")
            .load_collecting();
        assert_eq!(
            edges(&outcome),
            vec![
                (
                    "cfg/afkd.conf".to_string(),
                    1,
                    "plugins/notes/20-services.conf".to_string(),
                    "cfg/plugins/notes/20-services.conf".to_string(),
                ),
                (
                    "cfg/afkd.conf".to_string(),
                    2,
                    "plugins/notes/*.conf".to_string(),
                    "cfg/plugins/notes".to_string(),
                ),
            ]
        );
        // Co-reported, not swallowed: the edge list is about directives, the findings
        // about what could be read.
        assert_eq!(
            outcome
                .errors
                .iter()
                .filter(|f| matches!(f.error, ConfigError::ReadInclude { .. }))
                .count(),
            2,
            "{:?}",
            outcome.errors
        );
    }

    #[test]
    fn a_glob_that_matches_nothing_still_records_its_edge() {
        // The directory lists (so it is a warning, not a fault) and matches nothing. The
        // directive is still written, so the edge is still there.
        let loader = MemoryLoader::new()
            .with("cfg/afkd.conf", "include \"conf.d/*.conf\"\n")
            .with("cfg/conf.d/notes.md", "not a config\n");
        let outcome = ConfigLoader::builder()
            .loader(loader)
            .root("cfg/afkd.conf")
            .load_collecting();
        assert_eq!(
            edges(&outcome),
            vec![(
                "cfg/afkd.conf".to_string(),
                1,
                "conf.d/*.conf".to_string(),
                "cfg/conf.d".to_string(),
            )]
        );
        assert!(
            matches!(
                outcome.warnings.as_slice(),
                [ConfigWarning::EmptyIncludeGlob { .. }]
            ),
            "{:?}",
            outcome.warnings
        );
    }

    #[test]
    fn a_diamond_records_two_edges_for_one_file_read() {
        // `files` is the READ closure and dedups; `includes` is the DIRECTIVE closure and
        // does not. Two files naming the same fragment are two `include` lines an
        // operator would have to edit, even though it is spliced once.
        let loader = MemoryLoader::new()
            .with("main.conf", "include \"a.conf\"\ninclude \"b.conf\"\n")
            .with("a.conf", "include \"leaf.conf\"\n")
            .with("b.conf", "include \"leaf.conf\"\n")
            .with("leaf.conf", "\n");
        let outcome = ConfigLoader::builder()
            .loader(loader)
            .root("main.conf")
            .load_collecting();
        assert_eq!(
            checked(&outcome),
            ["main.conf", "a.conf", "leaf.conf", "b.conf"]
        );
        assert_eq!(
            edges(&outcome)
                .iter()
                .map(|(file, line, ..)| (file.clone(), *line))
                .collect::<Vec<_>>(),
            vec![
                ("main.conf".to_string(), 1),
                ("a.conf".to_string(), 1),
                ("main.conf".to_string(), 2),
                ("b.conf".to_string(), 1),
            ],
            "the second reach of leaf.conf is spliced once but written twice"
        );
    }

    #[test]
    fn a_wildcard_in_the_directory_part_records_no_edge() {
        // There is nothing it resolves to — expansion lists one directory and never walks
        // a tree — so the fault names it and the edge list stays honest about paths.
        let loader = MemoryLoader::new().with("cfg/afkd.conf", "include \"plugins/*/x.conf\"\n");
        let outcome = ConfigLoader::builder()
            .loader(loader)
            .root("cfg/afkd.conf")
            .load_collecting();
        assert!(outcome.includes.is_empty(), "{:?}", outcome.includes);
        assert!(
            outcome
                .errors
                .iter()
                .any(|f| matches!(f.error, ConfigError::IncludeGlobInDirectory { .. })),
            "{:?}",
            outcome.errors
        );
    }

    #[test]
    fn a_fatal_bail_leaves_the_edge_list_partial() {
        // The same caveat `files` carries, for the same reason: the walk stops following
        // directives at the bail, so `b.conf`'s include was never reached.
        let loader = MemoryLoader::new()
            .with("main.conf", "include \"a.conf\"\ninclude \"b.conf\"\n")
            .with("a.conf", "workflow wa {\n  run_cmd \"true\"\n")
            .with("b.conf", "include \"c.conf\"\n")
            .with("c.conf", "\n");
        let outcome = ConfigLoader::builder()
            .loader(loader)
            .root("main.conf")
            .load_collecting();
        assert!(outcome.stopped_early);
        assert_eq!(
            edges(&outcome)
                .iter()
                .map(|(_, _, target, _)| target.clone())
                .collect::<Vec<_>>(),
            ["a.conf"],
            "the walk never reached b.conf's own directive"
        );
    }

    #[test]
    fn missing_main_config_is_a_structured_read_error() {
        let loader = MemoryLoader::new();
        let err = ConfigLoader::builder()
            .loader(loader)
            .root("afkd.conf")
            .load()
            .unwrap_err();
        assert!(matches!(err, ConfigError::ReadMainConfig { .. }));
    }

    #[test]
    fn missing_included_file_is_reported() {
        let err = load(r#"include "does-not-exist.conf""#).unwrap_err();
        assert!(matches!(err, ConfigError::ReadInclude { .. }));
    }

    #[test]
    fn include_cycle_is_detected() {
        let loader = MemoryLoader::new()
            .with("afkd.conf", "include \"cycle.conf\"")
            .with("cycle.conf", "include \"afkd.conf\"");
        let err = ConfigLoader::builder()
            .loader(loader)
            .root("afkd.conf")
            .load()
            .unwrap_err();
        match err {
            ConfigError::IncludeCycle { chain } => assert!(chain.len() >= 2),
            other => panic!("expected cycle, got {other:?}"),
        }
    }

    #[test]
    fn deep_acyclic_includes_fault_as_too_deep_not_a_cycle() {
        // A non-cyclic chain f0 -> f1 -> … -> f5 with a small depth bound faults as
        // IncludeTooDeep — distinct from a true cycle. Bounded: a handful of files.
        let mut loader = MemoryLoader::new();
        for i in 0..6 {
            loader = loader.with(
                format!("f{i}.conf"),
                format!("include \"f{}.conf\"\n", i + 1),
            );
        }
        let err = ConfigLoader::builder()
            .loader(loader)
            .root("f0.conf")
            .max_depth(3)
            .load()
            .unwrap_err();
        match err {
            ConfigError::IncludeTooDeep { limit, .. } => assert_eq!(limit, 3),
            other => panic!("expected include-too-deep, got {other:?}"),
        }
    }

    // --- patterned includes and the once-only rule ------------------------------

    /// The workflow names of a loaded config, in merged order — the cheapest read-back
    /// of *what was spliced, and in which order*.
    fn workflow_names(cfg: &Config) -> Vec<&str> {
        cfg.workflows.iter().map(|w| w.name.as_str()).collect()
    }

    /// Load `root` through `loader`, returning the config or panicking with the fault.
    fn load_root(loader: MemoryLoader, root: &str) -> Config {
        ConfigLoader::builder()
            .loader(loader)
            .root(root)
            .load()
            .unwrap_or_else(|e| panic!("expected {root} to load, got {e:?}"))
    }

    #[test]
    fn a_patterned_include_splices_every_match_at_its_reference_point() {
        // The drop-in shape: a `conf.d/` of fragments spliced where the directive sits,
        // resolved relative to the including file (which lives in `cfg/`, not `.`).
        let loader = MemoryLoader::new()
            .with(
                "cfg/afkd.conf",
                "workflow before { break }\ninclude \"conf.d/*.conf\"\nworkflow after { break }\n",
            )
            .with("cfg/conf.d/10-agents.conf", "workflow ten { break }\n")
            .with("cfg/conf.d/20-watch.conf", "workflow twenty { break }\n")
            // A fragment one level down is NOT reached: only the named directory is
            // listed, never walked.
            .with("cfg/conf.d/nested/deep.conf", "workflow deep { break }\n");
        let cfg = load_root(loader, "cfg/afkd.conf");
        assert_eq!(
            workflow_names(&cfg),
            ["before", "ten", "twenty", "after"],
            "each match splices at the directive's point of reference"
        );
    }

    #[test]
    fn a_bare_star_and_a_non_conf_pattern_expand_alike() {
        // The pattern is not `.conf`-flavoured: a bare `*` takes every non-hidden file,
        // and `*.txt` takes the one whose name matches — same code path, same order.
        let frags = || {
            MemoryLoader::new()
                .with("frags/a.txt", "workflow from_txt { break }\n")
                .with("frags/b.conf", "workflow from_conf { break }\n")
        };
        let bare = frags().with("afkd.conf", "include \"frags/*\"\n");
        assert_eq!(
            workflow_names(&load_root(bare, "afkd.conf")),
            ["from_txt", "from_conf"],
        );
        let txt = frags().with("afkd.conf", "include \"frags/*.txt\"\n");
        assert_eq!(
            workflow_names(&load_root(txt, "afkd.conf")),
            ["from_txt"],
            "a non-`.conf` pattern selects by name like any other"
        );
    }

    #[test]
    fn expansion_is_byte_ascending_not_insertion_or_numeric_order() {
        // Registration order, byte order and numeric order all disagree. Byte order is
        // the contract: `10-` before `2-`, the systemd/nginx convention (and the one
        // thing a user gets wrong). `MemoryLoader` iterates its `HashMap` in hash order,
        // so an unsorted expansion fails this rather than passing by luck.
        let loader = MemoryLoader::new()
            .with("afkd.conf", "include \"d/*.conf\"\n")
            .with("d/20-b.conf", "workflow twenty { break }\n")
            .with("d/2-c.conf", "workflow two { break }\n")
            .with("d/10-a.conf", "workflow ten { break }\n");
        assert_eq!(
            workflow_names(&load_root(loader, "afkd.conf")),
            // '1' < '2', and within the `2` prefix '-' (0x2d) < '0' (0x30).
            ["ten", "two", "twenty"],
        );
    }

    #[test]
    fn a_hidden_entry_is_never_expanded_into() {
        // The dotfile rule is flat: no pattern ever produces a `.`-leading entry, not
        // even a bare `*`. Proven for both, since a `*.conf` pattern could plausibly be
        // read as "the dot is part of the stem".
        let frags = || {
            MemoryLoader::new()
                .with("d/kept.conf", "workflow kept { break }\n")
                .with("d/.draft.conf", "workflow draft { break }\n")
        };
        for pattern in ["d/*.conf", "d/*"] {
            let loader = frags().with("afkd.conf", format!("include \"{pattern}\"\n"));
            assert_eq!(
                workflow_names(&load_root(loader, "afkd.conf")),
                ["kept"],
                "`{pattern}` must not reach the hidden fragment"
            );
        }
        // Naming it literally still works — that path goes nowhere near the matcher.
        let literal = frags().with("afkd.conf", "include \"d/.draft.conf\"\n");
        assert_eq!(workflow_names(&load_root(literal, "afkd.conf")), ["draft"],);
    }

    #[test]
    fn a_wildcard_in_a_directory_segment_faults_and_the_walk_continues() {
        // Only the file name may be patterned. A wildcard in a directory segment says
        // so, located at the directive, instead of reporting a file that never existed.
        let src = "include \"conf.*/x.conf\"\ninclude \"good.conf\"\ninclude \"missing.conf\"\n";
        let loader = || {
            MemoryLoader::new()
                .with("afkd.conf", src)
                .with("conf.d/x.conf", "workflow x { break }\n")
                .with("good.conf", "workflow good { break }\n")
        };
        // The first-fault walk stops at it.
        let err = ConfigLoader::builder()
            .loader(loader())
            .root("afkd.conf")
            .load()
            .unwrap_err();
        match &err {
            ConfigError::IncludeGlobInDirectory { pattern, line } => {
                assert_eq!(pattern, "conf.*/x.conf", "the target as written");
                assert_eq!(*line, 1);
            }
            other => panic!("expected a directory-wildcard fault, got {other:?}"),
        }
        // It is recoverable: the collecting walk records it at the includer's line and
        // keeps going — the later good include splices, the later bad one also reports.
        let outcome = ConfigLoader::builder()
            .loader(loader())
            .root("afkd.conf")
            .load_collecting();
        let finding = find_error(&outcome, |e| {
            matches!(e, ConfigError::IncludeGlobInDirectory { .. })
        });
        assert_eq!(finding.file, std::path::Path::new("afkd.conf"));
        assert_eq!(finding.error.line(), Some(1), "located at the directive");
        assert!(!finding.error.is_fatal(), "recorded and skipped, not fatal");
        assert!(!outcome.stopped_early);
        assert_eq!(
            checked(&outcome),
            ["afkd.conf", "good.conf"],
            "the walk carried on past the bad pattern"
        );
        assert!(
            outcome
                .errors
                .iter()
                .any(|f| matches!(f.error, ConfigError::ReadInclude { .. })),
            "the later missing include still reports: {:?}",
            outcome.errors
        );
    }

    #[test]
    fn a_pattern_matching_nothing_warns_and_still_loads() {
        // The directory reads fine, it just holds nothing matching — legal (an empty
        // drop-in directory is a fine starting state) but never silent.
        let loader = MemoryLoader::new()
            .with("afkd.conf", "workflow w { break }\ninclude \"d/*.conf\"\n")
            .with("d/notes.md", "workflow ignored { break }\n");
        let (cfg, warnings) = ConfigLoader::builder()
            .loader(loader)
            .root("afkd.conf")
            .load_with_warnings()
            .unwrap();
        assert_eq!(workflow_names(&cfg), ["w"], "the include added nothing");
        match warnings.as_slice() {
            [ConfigWarning::EmptyIncludeGlob {
                pattern,
                line,
                file,
            }] => {
                assert_eq!(pattern, "d/*.conf", "the target as written");
                assert_eq!(*line, 2);
                assert_eq!(file, std::path::Path::new("afkd.conf"), "the includer");
            }
            other => panic!("expected one empty-glob warning, got {other:?}"),
        }
    }

    #[test]
    fn a_pattern_under_a_missing_directory_reports_the_read_fault() {
        // An *unlistable* directory is a different case from an empty match: it is the
        // missing-include fault, against the directory path, exactly as a missing
        // literal include is — and recoverable in collecting mode the same way.
        let loader = || MemoryLoader::new().with("afkd.conf", "include \"absent/*.conf\"\n");
        let err = ConfigLoader::builder()
            .loader(loader())
            .root("afkd.conf")
            .load()
            .unwrap_err();
        match &err {
            ConfigError::ReadInclude { path, line } => {
                assert_eq!(path, std::path::Path::new("absent"));
                assert_eq!(*line, 1);
            }
            other => panic!("expected a read fault, got {other:?}"),
        }
        let outcome = ConfigLoader::builder()
            .loader(loader())
            .root("afkd.conf")
            .load_collecting();
        assert!(outcome.warnings.is_empty(), "a fault, not the nudge");
        let finding = find_error(&outcome, |e| matches!(e, ConfigError::ReadInclude { .. }));
        assert_eq!(finding.file, std::path::Path::new("absent"));
    }

    #[test]
    fn a_fragment_reached_twice_is_spliced_once() {
        // Reached twice, spliced once.
        let loader = MemoryLoader::new()
            .with("main.conf", "include \"a.conf\"\ninclude \"b.conf\"\n")
            .with("a.conf", "include \"shared.conf\"\n")
            .with("b.conf", "include \"shared.conf\"\n")
            .with(
                "shared.conf",
                "const HELPER \"/opt/helper\"\n\
                 workflow helper { run_cmd \"@HELPER\" }\n\
                 service shared_svc { trigger interval { every 1h } run { break } }\n",
            );
        let cfg = load_root(loader, "main.conf");
        assert_eq!(workflow_names(&cfg), ["helper"]);
        assert_eq!(cfg.services.len(), 1, "the service is spliced once");
        assert_eq!(cfg.services[0].name, "shared_svc");
    }

    #[test]
    fn a_cycle_still_faults_even_though_the_file_is_already_visited() {
        // The check order is load-bearing: in `a → b → a`, `a` is BOTH an ancestor and
        // already visited. The ancestor check must win, or afkd loses its cycle
        // diagnostic entirely — under the reverse order the second reach of `a` is
        // skipped as visited, the load returns `Ok`, and this test goes red on the
        // `unwrap_err` rather than passing vacuously.
        let loader = MemoryLoader::new()
            .with("a.conf", "include \"b.conf\"\n")
            .with("b.conf", "include \"a.conf\"\n");
        let err = ConfigLoader::builder()
            .loader(loader)
            .root("a.conf")
            .load()
            .unwrap_err();
        match err {
            ConfigError::IncludeCycle { chain } => assert_eq!(
                chain,
                [
                    std::path::PathBuf::from("a.conf"),
                    std::path::PathBuf::from("b.conf"),
                    std::path::PathBuf::from("a.conf"),
                ],
                "the chain names the loop"
            ),
            other => panic!("expected a cycle, got {other:?}"),
        }
        // An explicitly-named self-include is the degenerate case of the same thing.
        let selfish = MemoryLoader::new().with("a.conf", "include \"a.conf\"\n");
        assert!(matches!(
            ConfigLoader::builder()
                .loader(selfish)
                .root("a.conf")
                .load()
                .unwrap_err(),
            ConfigError::IncludeCycle { .. }
        ));
    }

    #[test]
    fn a_bare_pattern_skips_the_file_it_is_written_in() {
        // "Include everything beside me" must do the obvious thing: the includer matches
        // its own pattern and is skipped, not reported as a cycle — the author never
        // named it.
        let loader = MemoryLoader::new()
            .with("cfg/main.conf", "include \"*.conf\"\n")
            .with("cfg/other.conf", "workflow other { break }\n");
        let cfg = load_root(loader, "cfg/main.conf");
        assert_eq!(workflow_names(&cfg), ["other"]);

        // And when the includer is the ONLY match: still no fault — and no warning
        // either, since the pattern DID match; the member was merely already in play.
        let alone = MemoryLoader::new().with("cfg/main.conf", "include \"*.conf\"\n");
        let (cfg, warnings) = ConfigLoader::builder()
            .loader(alone)
            .root("cfg/main.conf")
            .load_with_warnings()
            .unwrap();
        assert!(cfg.workflows.is_empty());
        assert!(
            warnings.is_empty(),
            "the pattern matched; nothing was left to splice: {warnings:?}"
        );
    }

    #[test]
    fn an_expanded_chain_still_hits_the_depth_bound() {
        // Expansion changes nothing about the depth bound: each member is walked exactly
        // as a literal include, so a patterned chain overruns the same way a named one
        // does (and reports the bound, not a cycle).
        let mut loader = MemoryLoader::new();
        for i in 0..6 {
            loader = loader.with(
                format!("d{i}/f.conf"),
                format!("include \"../d{}/*.conf\"\n", i + 1),
            );
        }
        let err = ConfigLoader::builder()
            .loader(loader)
            .root("d0/f.conf")
            .max_depth(3)
            .load()
            .unwrap_err();
        match err {
            ConfigError::IncludeTooDeep { limit, .. } => assert_eq!(limit, 3),
            other => panic!("expected include-too-deep, got {other:?}"),
        }
    }

    #[test]
    fn a_broken_include_reports_once_per_directive() {
        // A file that failed to READ is never marked visited, so the second directive
        // naming it reports too — the once-only rule dedupes splices, not diagnostics.
        let loader = MemoryLoader::new().with(
            "main.conf",
            "include \"missing.conf\"\ninclude \"missing.conf\"\n",
        );
        let outcome = ConfigLoader::builder()
            .loader(loader)
            .root("main.conf")
            .load_collecting();
        let lines: Vec<usize> = outcome
            .errors
            .iter()
            .filter_map(|f| match f.error {
                ConfigError::ReadInclude { line, .. } => Some(line),
                _ => None,
            })
            .collect();
        assert_eq!(lines, [1, 2], "one finding per directive");
        assert_eq!(checked(&outcome), ["main.conf"]);
    }

    #[test]
    fn walk_warnings_precede_semantic_ones_on_both_surfaces() {
        // The walk is the only parse-phase warning source, and its notes lead — the
        // ordering `load_collecting` already states for errors. One fixture, both
        // loading surfaces, so the two cannot drift.
        let loader = || {
            MemoryLoader::new()
                .with(
                    "afkd.conf",
                    "include \"d/*.conf\"\nbind {\n  listen \"198.51.100.4:7777\"\n  \
                     password none\n}\n",
                )
                .with("d/notes.md", "workflow ignored { break }\n")
        };
        let expected = [
            "afkd.conf:1  No file matches `d/*.conf` — the include adds nothing  \
             → Check the directory and the pattern, or drop the include",
            "afkd.conf:2  Unauthenticated TCP endpoint — `password none` waives the shared \
             secret  → Restrict `listen` to a trusted address, or set a `password`",
        ];
        let (_cfg, warnings) = ConfigLoader::builder()
            .loader(loader())
            .root("afkd.conf")
            .load_with_warnings()
            .unwrap();
        let rendered: Vec<String> = warnings.iter().map(|w| w.to_string()).collect();
        assert_eq!(rendered, expected, "load_with_warnings");

        let outcome = ConfigLoader::builder()
            .loader(loader())
            .root("afkd.conf")
            .load_collecting();
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        let rendered: Vec<String> = outcome.warnings.iter().map(|w| w.to_string()).collect();
        assert_eq!(rendered, expected, "load_collecting");
    }

    // --- K. env & includes (file/loader level) ---------------------------------

    /// K103/K105: a service `env { … }` baseline parses its bindings whether they
    /// are `;`-separated on one line or newline-separated, and an empty block is
    /// allowed; each binding value is stored verbatim (no interpolation at the
    /// config layer, ADR-0023). Two bindings packed on one line with only
    /// whitespace are a `MissingSeparator` fault (ADR-0007 §2.2) — the separator
    /// requirement covers env bindings like every other in-block loop.
    #[test]
    fn env_block_spacing_and_emptiness() {
        let semis =
            load("service s { trigger interval { every 1h } env { A \"1\"; B \"2\" } }").unwrap();
        let newlines =
            load("service s { trigger interval { every 1h } env {\nA \"1\"\nB \"2\"\n} }").unwrap();
        for cfg in [&semis, &newlines] {
            let names: Vec<&str> = cfg.services[0]
                .env
                .iter()
                .map(|b| b.name.as_str())
                .collect();
            assert_eq!(names, vec!["A", "B"]);
        }
        // Space-only separation between two bindings is now rejected.
        assert!(matches!(
            load("service s { trigger interval { every 1h } env { A \"1\" B \"2\" } }")
                .unwrap_err(),
            ConfigError::MissingSeparator { .. }
        ));
        // K104: a `$`-bearing value is stored verbatim (interpolation, if any, is a
        // later concern — the config layer neither expands nor rejects it).
        let interp =
            load("service s { trigger interval { every 1h } env { A \"$HOME/x\" } }").unwrap();
        assert_eq!(interp.services[0].env[0].value, "$HOME/x");
        // An empty env block is allowed.
        let empty = load("service s { trigger interval { every 1h } env { } }").unwrap();
        assert!(empty.services[0].env.is_empty());
    }

    /// K105: a duplicate env key is a `DuplicateEnvKey`, and a malformed name is a
    /// `BadEnvName` — the binding-block validation the loader path surfaces.
    #[test]
    fn env_duplicate_and_bad_name_fault() {
        assert!(matches!(
            load("service s { trigger interval { every 1h } env { FOO \"1\"; FOO \"2\" } }")
                .unwrap_err(),
            ConfigError::DuplicateEnvKey { .. }
        ));
        assert!(matches!(
            load("service s { trigger interval { every 1h } env { 1bad \"x\" } }").unwrap_err(),
            ConfigError::BadEnvName { .. }
        ));
    }

    /// K107: `include "f"` tolerates spacing and a glued `include"f"` (the quote is
    /// a token boundary), and a missing target is a structured `ReadInclude`.
    #[test]
    fn include_spacing_glued_and_missing() {
        let spaced = MemoryLoader::new()
            .with("afkd.conf", "include   \"more.conf\"\n")
            .with("more.conf", "workflow w { break }\n");
        assert_eq!(
            ConfigLoader::builder()
                .loader(spaced)
                .root("afkd.conf")
                .load()
                .unwrap()
                .workflows
                .len(),
            1
        );
        // Glued: `include"more.conf"` lexes as the keyword word plus a `Str`.
        let glued = MemoryLoader::new()
            .with("afkd.conf", "include\"more.conf\"\n")
            .with("more.conf", "workflow w { break }\n");
        assert_eq!(
            ConfigLoader::builder()
                .loader(glued)
                .root("afkd.conf")
                .load()
                .unwrap()
                .workflows
                .len(),
            1
        );
        // A missing include target is a structured read error.
        assert!(matches!(
            load(r#"include "nope.conf""#).unwrap_err(),
            ConfigError::ReadInclude { .. }
        ));
    }

    /// K108: an `include` splices at its reference point (definitions land in source
    /// order around it) and nested includes are followed depth-first.
    #[test]
    fn include_splices_at_reference_point_and_nests() {
        let loader = MemoryLoader::new()
            .with(
                "afkd.conf",
                "workflow a { break }\ninclude \"mid.conf\"\nworkflow z { break }\n",
            )
            .with("mid.conf", "include \"leaf.conf\"\nworkflow m { break }\n")
            .with("leaf.conf", "workflow l { break }\n");
        let cfg = ConfigLoader::builder()
            .loader(loader)
            .root("afkd.conf")
            .load()
            .unwrap();
        let names: Vec<&str> = cfg.workflows.iter().map(|w| w.name.as_str()).collect();
        // Depth-first at the reference point: a, then mid's include (leaf, m), then z.
        assert_eq!(names, vec!["a", "l", "m", "z"]);
    }

    // --- L. file-level encoding / degenerate files ------------------------------

    /// L110/L114: a file with no trailing newline still loads, and a blank,
    /// whitespace-only, or comments-only file loads to an empty config (no fault).
    #[test]
    fn degenerate_files_load_to_an_empty_config() {
        // No trailing newline after the closing `}`.
        assert_eq!(load("workflow w { break }").unwrap().workflows.len(), 1);
        // Blank / whitespace-only / comments-only ⇒ an empty, valid config.
        for src in ["", "   \n\t\n", "# only a comment\n# and another\n"] {
            let cfg = load(src).unwrap();
            assert!(
                cfg.workflows.is_empty()
                    && cfg.services.is_empty()
                    && cfg.agents.is_empty()
                    && cfg.sandboxes.is_empty(),
                "expected an empty config for {src:?}",
            );
        }
    }

    /// L109: a CRLF file loads identically to its LF form — the `\r` is skipped and
    /// only `\n` terminates, so tokens (and the resulting config) are uncorrupted.
    #[test]
    fn crlf_file_loads_identically_to_lf() {
        let lf = "workflow w {\n  run_cmd \"x\"\n  break\n}\n";
        let crlf = lf.replace('\n', "\r\n");
        assert_eq!(load(lf).unwrap(), load(&crlf).unwrap());
    }

    /// Variant-invariance backstop: a representative multi-construct config parses to
    /// the **identical** [`Config`] fully-spaced and fully-glued (every brace-adjacent
    /// space removed). Kept on one line so the two forms are line-for-line identical,
    /// isolating spacing as the only difference (the corpus-level guarantee the
    /// per-construct grammar tables assert construct-by-construct).
    #[test]
    fn a_multi_construct_config_is_invariant_spaced_vs_glued() {
        let spaced = concat!(
            r#"sandbox s { network none } "#,
            r#"agent a { worker k { model opus } } "#,
            r#"workflow w { times 2 { if is_file "p" { in_sandbox s { run_cmd "x" } } else { break } } } "#,
            r#"service svc { trigger interval { every 1h } run { run_agent a { prompt "go" } } }"#,
        );
        assert_eq!(load(spaced).unwrap(), load(&glue_braces(spaced)).unwrap());
    }

    /// Remove every space directly adjacent to a `{` or `}` (before/after `{`, before
    /// `}`), leaving newlines and all other spaces untouched — the "fully glued"
    /// form, line-for-line identical to the input.
    fn glue_braces(s: &str) -> String {
        let chars: Vec<char> = s.chars().collect();
        let mut out = String::new();
        for (i, &c) in chars.iter().enumerate() {
            if c == ' ' {
                let prev = i.checked_sub(1).and_then(|j| chars.get(j)).copied();
                let next = chars.get(i + 1).copied();
                if next == Some('{') || prev == Some('{') || next == Some('}') {
                    continue;
                }
            }
            out.push(c);
        }
        out
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: crate::DEFAULT_PROPTEST_CASES, max_shrink_iters: 2000, ..ProptestConfig::default() })]

        /// Include resolution terminates on bounded arbitrary include graphs (all
        /// edges point at existing in-memory files), ending in success or a detected
        /// cycle — never a hang or a panic.
        #[test]
        fn include_resolution_terminates_on_bounded_graphs(
            edges in prop::collection::vec(prop::collection::vec(0usize..6, 0..4), 1..6)
        ) {
            let n = edges.len();
            let mut loader = MemoryLoader::new();
            for (i, targets) in edges.iter().enumerate() {
                let mut content = String::new();
                for &t in targets {
                    content.push_str(&format!("include \"f{}.conf\"\n", t % n));
                }
                loader = loader.with(format!("f{i}.conf"), content);
            }
            let result = ConfigLoader::builder()
                .loader(loader)
                .root("f0.conf")
                .load();
            let acceptable = matches!(result, Ok(_) | Err(ConfigError::IncludeCycle { .. }));
            prop_assert!(acceptable, "unexpected include result: {:?}", result);
        }
    }
}

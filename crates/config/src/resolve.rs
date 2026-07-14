//! Include resolution: the [`ConfigLoader`] builder and the include-walk driver.
//!
//! This is the **only** module that drives the [`SourceLoader`] seam. It reads
//! each file, hands its text to the pure [`crate::grammar`], and splices the
//! returned file-local definitions into one merged — but still *unvalidated* —
//! [`RawConfig`], following deferred `include` targets depth-first. It owns the
//! include stack, cycle detection, and the include-depth bound; the merged
//! result is handed to [`crate::validate`] for the semantic pass.

use std::path::{Path, PathBuf};

use crate::env::{EnvLookup, ProcessEnv};
use crate::error::ConfigError;
use crate::grammar::{self, Item};
use crate::lexer::lex;
use crate::loader::{normalize, resolve_include, FsLoader, SourceLoader};
use crate::model::{Config, Step};
use crate::raw::{Located, RawConfig};
use crate::report::{Finding, LoadOutcome};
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
    /// semantic validation pass over it. Any non-fatal deprecation warnings are
    /// dropped — use [`Self::load_with_warnings`] to receive them.
    pub fn load(self) -> Result<Config, ConfigError> {
        self.run().map(|(cfg, _warnings)| cfg)
    }

    /// Load and validate the configuration, returning the validated [`Config`]
    /// **and** any non-fatal [`ConfigWarning`]s a successful load raised (currently
    /// deprecated `service`-key spellings). Warnings ride only the `Ok` path: a
    /// fatal config returns `Err` and drops them.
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
            raw: RawConfig::default(),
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
        validate::validate(walk.raw)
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
        let LoadOutcome {
            config: cfg,
            errors: semantic_errors,
            warnings,
            stopped_early: _,
            // The file list is the walk's to report; the semantic pass reads no files.
            files: _,
        } = semantic;
        errors.extend(semantic_errors);
        let cfg = if errors.is_empty() { cfg } else { None };
        LoadOutcome {
            config: cfg,
            errors,
            warnings,
            stopped_early: false,
            files: walk.files,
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
    /// Every file the walk read, in discovery order, deduplicated by [`normalize`].
    /// Separate from `stack` because that one pops as the walk unwinds (it is the
    /// ancestor chain for cycle detection), so no record of the closure survives it.
    files: Vec<PathBuf>,
    raw: RawConfig,
    errors: Vec<Finding>,
    stopped_early: bool,
}

impl CollectingWalk<'_> {
    /// Read, lex, and recover-parse the file at `path`, folding its parse findings and
    /// splicing its definitions into the accumulating config. A fatal parse/walk fault
    /// stops the walk (flag set); a missing include is recoverable (recorded, skipped).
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

        // The read succeeded, so this file is part of the checked closure. Every arm
        // that reports a read failure, a cycle, or a depth overrun `return`s above
        // this point, which is what keeps an unread file out of the list.
        if !self.files.contains(&key) {
            self.files.push(key.clone());
        }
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
                    let resolved = resolve_include(file, Path::new(&target));
                    self.parse_file(&resolved, Origin::Include { line });
                }
                other => stamp_definition(&mut self.raw, other, file),
            }
        }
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
    raw: RawConfig,
}

impl Walk<'_> {
    /// Read, lex, and parse the file at `path`, splicing its definitions into
    /// the accumulating config and following its includes. `origin` selects the
    /// read-error variant.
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

        let text = self.loader.read(path).ok_or_else(|| match origin {
            Origin::Root => ConfigError::ReadMainConfig {
                path: path.to_path_buf(),
            },
            Origin::Include { line } => ConfigError::ReadInclude {
                path: path.to_path_buf(),
                line,
            },
        })?;

        self.stack.push(key);
        let tokens = lex(&text);
        let result = grammar::parse(&tokens).and_then(|parsed| self.splice(parsed, path));
        self.stack.pop();
        result
    }

    /// Splice a parsed file's items into the merged config, in source order:
    /// definitions are appended; an `include` is resolved relative to the
    /// referencing file and walked depth-first at its point of reference.
    fn splice(&mut self, parsed: grammar::ParsedFile, file: &Path) -> Result<(), ConfigError> {
        let items = stamp_flat_signals(&mut self.raw, parsed, file);
        for item in items {
            match item {
                Item::Include { target, line } => {
                    let resolved = resolve_include(file, Path::new(&target));
                    self.parse_file(&resolved, Origin::Include { line })?;
                }
                other => stamp_definition(&mut self.raw, other, file),
            }
        }
        Ok(())
    }
}

/// Stamp the including `file`'s path onto every file-flat signal `parsed` carries —
/// the unknown properties, duplicate blocks, missing-required blocks, and deprecated
/// keys the grammar recorded with a `PathBuf::new()` placeholder — and extend `raw`
/// with them, returning the file's items for the caller to splice in source order.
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
    // Stamp each deprecation with the including file — the same seam `stamp_fail_file`
    // fills `Step::Fail`'s file slot at, and the only place the file identity is
    // available (a flat list, so a straight loop suffices — no step-body recursion).
    for mut dep in parsed.deprecations {
        dep.file = file.to_path_buf();
        raw.deprecations.push(dep);
    }
    parsed.items
}

/// Splice one non-include definition (or directive) into `raw`, stamping the
/// including `file` onto its provenance: every `fail` step's file slot, the service
/// or sandbox's own inline `file`, and the [`Located`] wrapper carrying a workflow /
/// agent / sparkline directive's origin. Shared by both splice paths; the `Include`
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
            // Stamp the including file, like a deprecation, so a diagnostic pointing
            // at the sandbox def (the widening warning) renders a usable `path:line`
            // even across includes.
            sb.file = file.to_path_buf();
            sb.order = order;
            raw.sandboxes.push(sb);
        }
        Item::SparklineStyle(sel) => raw.sparkline_styles.push(Located {
            file: file.to_path_buf(),
            item: sel,
            order,
        }),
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

    /// ADR-0066: a service with no `group` key defaults to the basename of the file it
    /// was **defined** in, read off the splice — so a service in an `include`d fragment
    /// groups under *that fragment's* name, not the root's, while a root service groups
    /// under `afkd.conf`. This is the proof the default reads the spliced file.
    #[test]
    fn group_defaults_to_the_defining_fragment_basename() {
        let loader = MemoryLoader::new()
            .with(
                "afkd.conf",
                "include \"frag.conf\"\nservice root_svc { trigger interval { } }\n",
            )
            .with("frag.conf", "service frag_svc { trigger interval { } }\n");
        let cfg = ConfigLoader::builder()
            .loader(loader)
            .root("afkd.conf")
            .load()
            .unwrap();
        let group_of = |name: &str| {
            cfg.services
                .iter()
                .find(|s| s.name == name)
                .map(|s| s.group.as_str())
                .unwrap()
        };
        assert_eq!(group_of("frag_svc"), "frag.conf");
        assert_eq!(group_of("root_svc"), "afkd.conf");
    }

    #[test]
    fn splice_stamps_deprecations_with_the_including_file() {
        // Two services using the deprecated `root` key on the SAME
        // per-file line (line 1) but in DIFFERENT included files must carry
        // different `file`s — the flat per-file line number alone hides which file
        // to edit. `splice` stamps each deprecation with its including file.
        let loader = MemoryLoader::new()
            .with("main.conf", "include \"a.conf\"\ninclude \"b.conf\"\n")
            .with("a.conf", r#"service sa { trigger interval { } root "/a" }"#)
            .with("b.conf", r#"service sb { trigger interval { } root "/b" }"#);
        let (_, warnings) = ConfigLoader::builder()
            .loader(loader)
            .root("main.conf")
            .load_with_warnings()
            .unwrap();
        assert_eq!(warnings.len(), 2, "one per deprecated occurrence");
        match (&warnings[0], &warnings[1]) {
            (
                ConfigWarning::DeprecatedServiceKey {
                    line: la, file: fa, ..
                },
                ConfigWarning::DeprecatedServiceKey {
                    line: lb, file: fb, ..
                },
            ) => {
                // Same per-file line, different source files — the disambiguation.
                assert_eq!(*la, 1);
                assert_eq!(*lb, 1);
                assert_eq!(fa, std::path::Path::new("a.conf"));
                assert_eq!(fb, std::path::Path::new("b.conf"));
                assert_ne!(fa, fb);
            }
            other => panic!("expected two deprecation warnings, got {other:?}"),
        }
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
    fn a_service_body_walk_fault_in_an_included_file_is_located_at_that_file() {
        // A fault surfaced by a service-BODY dispatcher
        // (`reject_unknown_in_sandbox_refs`), not by `lower_services`, is still stamped
        // with the service's origin file — proving the `Located<Service>` batch-wrap
        // threads the file through the body walks, not just the raw-service checks.
        let outcome = collect_include(
            "include \"child.conf\"\n",
            "service s {\n  trigger interval { }\n  \
             on_trigger { in_sandbox missingg { run_cmd \"true\" } }\n}\n",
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
        // A diamond (`main` → `a`, `b`; both → `leaf`) re-reads `leaf`, because the
        // cycle `stack` pops as the walk unwinds. The visited set dedupes the listing by
        // the same normalized key, keeping first-discovery order.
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
            r#"service svc { trigger interval { every 1h } on_trigger { run_agent a { prompt "go" } } }"#,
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

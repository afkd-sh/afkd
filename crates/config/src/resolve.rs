//! Include resolution: the [`ConfigLoader`] builder and the include-walk driver.
//!
//! This is the **only** module that drives the [`SourceLoader`] seam. It reads
//! each file, hands its text to the pure [`crate::grammar`], and splices the
//! returned file-local definitions into one merged — but still *unvalidated* —
//! [`RawConfig`], following deferred `include` targets depth-first. It owns the
//! include stack, cycle detection, and the include-depth bound; the merged
//! result is handed to [`crate::validate`] for the semantic pass.

use std::path::{Path, PathBuf};

use crate::error::ConfigError;
use crate::grammar::{self, Item};
use crate::lexer::lex;
use crate::loader::{normalize, resolve_include, FsLoader, SourceLoader};
use crate::model::{Config, Step};
use crate::raw::RawConfig;
use crate::validate;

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
        }
    }
}

/// Builder for a configuration load, keeping the optional knobs (loader, root
/// path, include depth limit) out of a wide constructor.
pub struct ConfigLoaderBuilder {
    loader: Option<Box<dyn SourceLoader>>,
    root: Option<PathBuf>,
    max_depth: usize,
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

    /// Load and validate the configuration, returning the first fault on error.
    ///
    /// Walks the include graph into one merged unvalidated config, then runs the
    /// semantic validation pass over it.
    pub fn load(self) -> Result<Config, ConfigError> {
        let fs = FsLoader;
        let loader: &dyn SourceLoader = match &self.loader {
            Some(boxed) => boxed.as_ref(),
            None => &fs,
        };
        let root = self.root.unwrap_or_else(|| PathBuf::from("afkd.conf"));

        let mut walk = Walk {
            loader,
            max_depth: self.max_depth,
            stack: Vec::new(),
            raw: RawConfig::default(),
        };
        walk.parse_file(&root, Origin::Root)?;
        validate::validate(walk.raw)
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
        self.raw.unknown_props.extend(parsed.unknown_props);
        self.raw.duplicate_blocks.extend(parsed.duplicate_blocks);
        for item in parsed.items {
            match item {
                Item::Workflow(mut wf) => {
                    stamp_fail_file(&mut wf.steps, file);
                    self.raw.workflows.push(wf);
                }
                Item::Service(mut svc) => {
                    // Stamp every lifecycle body: `fail` may live in any of them.
                    stamp_fail_file(&mut svc.init, file);
                    stamp_fail_file(&mut svc.on_trigger, file);
                    stamp_fail_file(&mut svc.cleanup, file);
                    self.raw.services.push(svc);
                }
                Item::Agent(ag) => self.raw.agents.push(ag),
                Item::Sandbox(sb) => self.raw.sandboxes.push(sb),
                Item::Include { target, line } => {
                    let resolved = resolve_include(file, Path::new(&target));
                    self.parse_file(&resolved, Origin::Include { line })?;
                }
            }
        }
        Ok(())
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
            Step::If {
                guard,
                body,
                else_body,
                ..
            } => {
                stamp_fail_file(std::slice::from_mut(guard.as_mut()), file);
                stamp_fail_file(body, file);
                stamp_fail_file(else_body, file);
            }
            Step::Repeat { body, .. }
            | Step::InWorktree { body, .. }
            | Step::InSandbox { body, .. }
            | Step::InParallel { body, .. }
            | Step::InEnv { body, .. } => stamp_fail_file(body, file),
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

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, max_shrink_iters: 2000, ..ProptestConfig::default() })]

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

//! The accumulating-load data model: a [`Finding`] (an error located in a concrete
//! source file) and the [`LoadOutcome`] a collecting load returns.
//!
//! The ordinary load pipeline ([`crate::resolve::ConfigLoaderBuilder::load`]) reports
//! the **first** [`ConfigError`] and stops. The `validate` surface instead drives a
//! *collecting* variant that keeps walking, gathering every trustworthy fault. Those
//! faults need a `file` to render a `file:line` column (warnings already carry one via
//! [`crate::resolve`]); `Finding` is that seam — it pairs a `ConfigError` with the
//! file it was found in, threaded at the collection boundary.

use std::path::PathBuf;

use crate::error::ConfigError;
use crate::model::Config;
use crate::warning::ConfigWarning;

/// A [`ConfigError`] located in a concrete source file. `file` is the file the fault
/// was found in — for a parse-phase fault, the file being parsed (correct across
/// `include`s); for a semantic-phase fault, the construct's own file when it carries
/// one, else the root config path.
#[derive(Debug)]
pub struct Finding {
    /// The source file the fault was found in.
    pub file: PathBuf,
    /// The fault itself.
    pub error: ConfigError,
}

impl Finding {
    /// The `<file>:<line>` locating this finding — the clickable location a rendering
    /// layer left-aligns into a column (mirroring
    /// [`ConfigWarning::location`](crate::ConfigWarning::location)). For the
    /// **path-located** variants ([`ConfigError::line`] is `None`) it renders the bare
    /// path — their card message already carries the path, so a `:0` would be noise.
    pub fn location(&self) -> String {
        match self.error.line() {
            Some(line) => format!("{}:{line}", self.file.display()),
            None => self.file.display().to_string(),
        }
    }

    /// Whether the underlying fault is fatal (see [`ConfigError::is_fatal`]).
    pub fn is_fatal(&self) -> bool {
        self.error.is_fatal()
    }

    /// The location-free card body (see [`ConfigError::card_message`]).
    pub fn card_message(&self) -> String {
        self.error.card_message()
    }

    /// The `→ fix` hint (see [`ConfigError::fix_note`]).
    pub fn fix_note(&self) -> String {
        self.error.fix_note()
    }

    /// The "did you mean …?" candidate, if any (see [`ConfigError::suggestion`]).
    pub fn suggestion(&self) -> Option<&str> {
        self.error.suggestion()
    }
}

/// The result of a **collecting** load: the config (present iff the load produced
/// zero errors and thus lowered cleanly), every accumulated [`Finding`], the non-fatal
/// [`ConfigWarning`]s the load raised, and whether a fatal bail cut the scan short (so
/// the count is not exhaustive — the verdict flags `stopped early`).
#[derive(Debug, Default)]
pub struct LoadOutcome {
    /// The lowered config — `Some` **iff** `errors.is_empty()` (a clean lower).
    pub config: Option<Config>,
    /// Every accumulated fault, in discovery order (parse-phase then semantic-phase).
    pub errors: Vec<Finding>,
    /// Non-fatal warnings the load raised (deprecations, sandbox widening, empty
    /// workflows), in discovery order.
    pub warnings: Vec<ConfigWarning>,
    /// Whether a fatal fault cut the scan short before EOF (the count is not
    /// exhaustive).
    pub stopped_early: bool,
    /// The config files the walk read — the root followed by its `include` closure, in
    /// discovery order, deduplicated. A file that failed to read is never listed.
    ///
    /// **Not exhaustive when `stopped_early`**: the walk never reached EOF and stops
    /// following includes at the bail, so files beyond it were never read. A presentation
    /// layer must not render a partial list as full coverage.
    pub files: Vec<PathBuf>,
}

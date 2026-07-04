//! The merged, *unvalidated* configuration: the hand-off type between the
//! include-walk driver and the semantic pass.
//!
//! This neutral module lets [`crate::resolve`] (producer) and
//! [`crate::validate`] (consumer) share the DTO without depending on each other:
//! both depend one-way on `raw`, mirroring how the per-file DTOs
//! [`crate::grammar::RawService`] / [`crate::grammar::UnknownProperty`] flow
//! forward into both stages.

use crate::grammar::{DeprecatedKey, DuplicateBlock, MissingBlock, RawService, UnknownProperty};
use crate::model::{Agent, Sandbox, SparklineStyleSetting, Workflow};

/// The merged, *unvalidated* configuration the include walk assembles: model
/// definitions spliced in encounter order, with services still carrying an
/// optional trigger (see [`crate::grammar::RawService`]). Produced by
/// [`crate::resolve`] and handed to [`crate::validate`] to become a
/// [`crate::model::Config`].
#[derive(Default)]
pub(crate) struct RawConfig {
    pub workflows: Vec<Workflow>,
    pub services: Vec<RawService>,
    pub agents: Vec<Agent>,
    /// Named confinement-policy definitions, in encounter order, for
    /// [`crate::validate`] to name-check and for service references to resolve
    /// against.
    pub sandboxes: Vec<Sandbox>,
    /// Unrecognized block properties recorded across every file, in encounter
    /// order, for [`crate::validate`] to reject.
    pub unknown_props: Vec<UnknownProperty>,
    /// Repeated single-instance blocks (`worker`/`trigger`) recorded across every
    /// file, in encounter order, for [`crate::validate`] to reject.
    pub duplicate_blocks: Vec<DuplicateBlock>,
    /// Deprecated-but-accepted service keys (`root`/`on_trigger`) recorded across
    /// every file, in encounter order, for [`crate::validate`] to lower into the
    /// non-fatal [`ConfigWarning`](crate::ConfigWarning)s a successful load returns.
    pub deprecations: Vec<DeprecatedKey>,
    /// Wholly-absent required blocks recorded across every file, in encounter order,
    /// for [`crate::validate`] to turn into `MissingRequiredBlock` faults (D1).
    pub missing_required: Vec<MissingBlock>,
    /// Every top-level `sparkline_style` directive, in encounter order across all
    /// files, for [`crate::validate`] to collapse: none ⇒ `None`, one ⇒ that
    /// setting, two or more ⇒ a `DuplicateSparklineStyle` fault (the process-global
    /// directive may appear at most once).
    pub sparkline_styles: Vec<SparklineStyleSetting>,
}

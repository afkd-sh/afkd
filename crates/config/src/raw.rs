//! The merged, *unvalidated* configuration: the hand-off type between the
//! include-walk driver and the semantic pass.
//!
//! This neutral module lets [`crate::resolve`] (producer) and
//! [`crate::validate`] (consumer) share the DTO without depending on each other:
//! both depend one-way on `raw`, mirroring how the per-file DTOs
//! [`crate::grammar::RawService`] / [`crate::grammar::UnknownProperty`] flow
//! forward into both stages.

use std::path::PathBuf;

use crate::grammar::{
    DeprecatedKey, DuplicateBlock, MissingBlock, RawConst, RawForEach, RawMap, RawService,
    UnknownProperty,
};
use crate::model::{
    Agent, BindSetting, RunsDirSetting, Sandbox, SparklineStyleSetting, TopSetting, Workflow,
};

/// A definition (or directive) paired with the source file it was spliced in from.
///
/// [`Workflow`], [`Agent`], and [`SparklineStyleSetting`] are public model types
/// constructed in fixtures across the workspace, so adding a `file` field to them
/// would ripple through every struct-literal. `Located` keeps those public types
/// byte-for-byte and carries the provenance in the config-internal DTO instead —
/// the wrapper [`crate::validate`] reads (`.file`/`.item`) to locate a semantic
/// fault at its origin file. Services carry their `file` inline on the crate-private
/// [`RawService`], and sandboxes on [`Sandbox`], so only these three wrap.
pub(crate) struct Located<T> {
    /// The source file the item was spliced in from (stamped by [`crate::resolve`]).
    pub file: PathBuf,
    /// The wrapped definition or directive.
    pub item: T,
    /// The item's **merged order** — a monotonic rank stamped as [`crate::resolve`]
    /// splices it in, comparable across the whole include graph (see
    /// [`RawConfig::directive_order`]). The const pass ([`crate::consts`]) reads it to
    /// enforce declare-before-use: a config-body reference to a `const` declared at a
    /// *higher* order is a forward reference and a hard fault (ADR-0051, the §7 analog).
    pub order: usize,
}

/// The merged, *unvalidated* configuration the include walk assembles: model
/// definitions spliced in encounter order, with services still carrying an
/// optional trigger (see [`crate::grammar::RawService`]). Produced by
/// [`crate::resolve`] and handed to [`crate::validate`] to become a
/// [`crate::model::Config`].
#[derive(Default)]
pub(crate) struct RawConfig {
    pub workflows: Vec<Located<Workflow>>,
    pub services: Vec<RawService>,
    pub agents: Vec<Located<Agent>>,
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
    pub sparkline_styles: Vec<Located<SparklineStyleSetting>>,
    /// Every top-level `runs_dir` directive, in encounter order across all files,
    /// for [`crate::validate`] to collapse: none ⇒ `None`, one ⇒ that setting, two
    /// or more ⇒ a `DuplicateRunsDir` fault (the process-global directive may appear
    /// at most once). Each value is const-substituted in place before the collapse.
    pub runs_dirs: Vec<Located<RunsDirSetting>>,
    /// Every top-level `bind { … }` block, in encounter order across all files, for
    /// [`crate::validate`] to collapse: none ⇒ `None`, one ⇒ that setting, two or
    /// more ⇒ a `DuplicateBind` fault (the process-global server bind may appear at
    /// most once). Each block body is const-/env-substituted in place before collapse.
    pub binds: Vec<Located<BindSetting>>,
    /// Every top-level `top { … }` block, in encounter order across all files, for
    /// [`crate::validate`] to collapse exactly like [`binds`](RawConfig::binds): two
    /// or more ⇒ a `DuplicateTop` fault.
    pub tops: Vec<Located<TopSetting>>,
    /// Every top-level `const` directive, in encounter order across all files, for
    /// the post-merge substitution pass ([`crate::consts`]) to collect, dedup, and
    /// resolve before [`crate::validate`] lowers the tree (ADR-0051). Consts are
    /// resolved away and never appear in the lowered [`Config`](crate::model::Config).
    pub consts: Vec<Located<RawConst>>,
    /// Every top-level `map` directive, in encounter order across all files, for
    /// [`crate::validate`] to name-check (a duplicate map name is a hard error). A
    /// map is the raw material a later `foreach` slice stamps a block out over; this
    /// slice collects it, checks its well-formedness, and — like a `const` before its
    /// pass runs — carries it here without a consumer, never lowering it into the
    /// [`Config`](crate::model::Config) (ADR-0061 §1). The loop pass
    /// ([`crate::loops`]) reads it (never draining it) to expand each `foreach`.
    pub maps: Vec<Located<RawMap>>,
    /// Every top-level `foreach` directive, in encounter order across all files, for
    /// the loop pass ([`crate::loops`]) to expand — clone each body definition once
    /// per entry of its named [`RawMap`], substitute the loop variables, and stamp
    /// the results back into the definition vecs — **before** the const pass runs
    /// (ADR-0061 §7). The pass drains this vec, so no `foreach` residue survives into
    /// [`crate::validate`].
    pub foreaches: Vec<Located<RawForEach>>,
    /// A monotonic counter stamping the **merged order** of **every** top-level item
    /// as [`crate::resolve::stamp_definition`] splices it in (carried on each
    /// [`Located::order`], and inline on [`RawService`]/[`Sandbox`]). It is what lets
    /// the loop pass tell a map declared *before* a `foreach` from one declared *after*
    /// it (ADR-0061 §7), and the const pass tell a `const` declared before a body
    /// reference from one declared after it (ADR-0051, the same divergence from
    /// order-independence) — both across the whole include graph.
    pub directive_order: usize,
}

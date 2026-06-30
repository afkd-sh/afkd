//! The control-flow result vocabulary a step yields to its sequence.
//!
//! A leaf value type with no logic and no dependencies: the interpreter
//! produces it, the step-runner seam (`StepsRunner::run_once`) returns it, and
//! the sequence runner reacts to it. Keeping it here — rather than inside the
//! interpreter — lets [`crate::step`] name it in the [`crate::step::StepsRunner`]
//! seam without depending *upward* on the interpreter (ADR-0005 decision 8: the
//! seam definitions sit below the control flow).

/// What a step yields to the sequence that runs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    /// Carry on to the next step.
    Proceed,
    /// Stop the enclosing sequence and an enclosing [`afkd_config::Step::Repeat`].
    Break,
    /// Abort the sequence and travel outward, carrying a reason.
    Fault(String),
}

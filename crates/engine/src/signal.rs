//! The control-flow result vocabulary a step yields, kept below the interpreter so the
//! [`crate::step::StepsRunner`] seam can name it without depending upward.

/// What a step yields to the sequence that runs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    /// Carry on to the next step.
    Proceed,
    /// Stop the enclosing sequence without faulting it.
    Break,
    /// Abort the sequence and travel outward, carrying a reason.
    Fault(String),
}

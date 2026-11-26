//! The control-flow result vocabulary a step yields, kept below the interpreter so the
//! [`crate::step::StepsRunner`] seam can name it without depending upward.

use serde::{Deserialize, Serialize};

/// What a step yields to the sequence that runs it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Signal {
    /// Carries on to the next step.
    Proceed,
    /// Stops the enclosing sequence without faulting it.
    Break,
    /// Aborts the sequence and travel outward, carrying a reason.
    Fault(String),
}

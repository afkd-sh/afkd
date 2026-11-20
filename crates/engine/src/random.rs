//! The random seam: [`Random`], the source `std:rnd` draws from (reference §14.20). Satisfied
//! in `afkd-system` by the operating system's secure random source and faked in tests, so
//! the engine never asks the machine itself.

use std::io;

/// The source `std:rnd` draws from (reference §14.20): the operating system's secure random
/// source in `afkd-system`, with no seed, faked in tests.
pub trait Random {
    /// Fills `bytes` with random bytes.
    ///
    /// # Errors
    ///
    /// The source could not be read, which a call of `std:rnd` reports as a fault.
    fn fill(&self, bytes: &mut [u8]) -> io::Result<()>;
}

//! The real [`Random`] adapter: the operating system's secure random source, which `std:rnd`
//! draws from (reference §14.20).

use std::io;

use afkd_engine::random::Random;

/// The operating system's secure random source, as `getrandom` reads it: `getrandom(2)` on
/// Linux, `getentropy` on macOS and `ProcessPrng` on Windows. It has no seed, so no two runs
/// draw alike.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemRandom;

impl Random for SystemRandom {
    fn fill(&self, bytes: &mut [u8]) -> io::Result<()> {
        getrandom::fill(bytes).map_err(io::Error::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_fills_differ() {
        let (mut first, mut second) = ([0; 16], [0; 16]);
        SystemRandom.fill(&mut first).unwrap();
        SystemRandom.fill(&mut second).unwrap();
        assert_ne!(first, second);
        assert_ne!(first, [0; 16]);
    }

    #[test]
    fn an_empty_fill_reads_nothing() {
        SystemRandom.fill(&mut []).unwrap();
    }
}

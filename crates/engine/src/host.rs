//! The host seam: [`Host`], what `core:os` reads off the machine afkd runs on (lang-v2
//! §14.12). Satisfied in `afkd-system` and faked in tests, so the engine never asks the
//! machine itself.

/// What `core:os` reads off the machine afkd runs on (lang-v2 §14.12): satisfied in
/// `afkd-system`, faked in tests.
pub trait Host {
    /// The machine's name, as `gethostname(2)` gives it; bytes that are not UTF-8 read as
    /// U+FFFD.
    fn hostname(&self) -> String;

    /// The first regular file with an execute bit named `program` in the absolute
    /// directories of `path`, or of the daemon's own `PATH` when `path` is `None`, as
    /// `<dir>/<program>`; `None` when there is none or its path is not UTF-8.
    fn which(&self, program: &str, path: Option<&str>) -> Option<String>;
}

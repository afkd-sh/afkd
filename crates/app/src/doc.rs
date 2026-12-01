//! `afkd doc`: what a package declares, or one of its names in full, over the std packages,
//! the plugins installed on this machine and the config's own packages.

use std::path::Path;

use afkd_lang::DocError;
use afkd_plugin_host::configload;
use afkd_plugin_host::plugins::PluginsRoot;

use crate::factories::ProviderRegistry;

/// What `afkd doc` prints for `package`, or for its `name`: the std packages, the plugins
/// installed on this machine and the config whose entry file is `entry`, which adds none when
/// it is not a readable `.afk` file. A package is named by its whole name or by a short name
/// only it has.
///
/// # Errors
///
/// [`DocError`] for a package no one has, a short name two packages share, or a name the
/// package does not declare, each with the nearest name when there is one.
pub fn doc_installed(entry: &Path, package: &str, name: Option<&str>) -> Result<String, DocError> {
    // A manifest that does not read is `validate`'s to report: its plugin shows no names.
    let (providers, _manifest_faults) = ProviderRegistry::from_root(&PluginsRoot::installed());
    let packages = configload::doc_packages(entry, &providers.plugins, crate::agents());
    afkd_lang::lookup(&packages, package, name)
}

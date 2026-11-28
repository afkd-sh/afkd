//! Prints the lexicon of the standard library, the markdown page the site publishes at
//! `/docs/stdlib`, generated from the checker's own table. Its one caller is the site's
//! build; a function without a one-line
//! description, or without a full one (a parameter, a returns or an errors text, or a
//! defaulted parameter's description that does not name its default), and a type, a field
//! or an enum value without a one-line description, fails it, naming each.
//! The agent kinds are the ones the workspace's crates declare, each
//! crate's `afkd-plugin.toml` beside this one, read in the order of the crates' directories.

use std::fs;
use std::path::Path;
use std::process::ExitCode;
use std::sync::LazyLock;

use afkd_lang::manifest::read_agent;
use afkd_lang::AgentDecl;

/// The file an agent kind's crate declares it in.
const MANIFEST: &str = "afkd-plugin.toml";

/// The workspace crates' agent kinds, or the one-line problem that refuses one.
static AGENTS: LazyLock<Result<Vec<AgentDecl>, String>> = LazyLock::new(|| {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or("the crate has no parent directory")?;
    let entries = fs::read_dir(crates).map_err(|e| format!("{}: {e}", crates.display()))?;
    let mut paths: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path().join(MANIFEST))
        .filter(|path| path.is_file())
        .collect();
    paths.sort();
    paths
        .iter()
        .map(|path| {
            let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
            read_agent(&text).map_err(|problem| format!("{} {problem}", path.display()))
        })
        .collect()
});

fn main() -> ExitCode {
    let page = AGENTS
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|agents| afkd_lang::std_lexicon(agents));
    match page {
        Ok(page) => {
            print!("{page}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("std_lexicon: {message}");
            ExitCode::FAILURE
        }
    }
}

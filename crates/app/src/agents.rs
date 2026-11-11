//! The agent kinds afkd builds a worker for, each declared by its own crate's manifest and
//! read through the plugin manifest reader: the set every load, `fmt` and the install verbs
//! hand the language, which compiles in none.

use std::sync::LazyLock;

use afkd_lang::manifest::read_agent;
use afkd_lang::AgentDecl;

/// claude's and codex's manifests, in the order their kinds are listed.
const MANIFESTS: [&str; 2] = [afkd_claude::MANIFEST, afkd_codex::MANIFEST];

static AGENTS: LazyLock<Vec<AgentDecl>> = LazyLock::new(|| {
    MANIFESTS
        .iter()
        .map(|text| {
            read_agent(text).unwrap_or_else(|problem| panic!("an agent kind's manifest {problem}"))
        })
        .collect()
});

/// The agent kinds a load knows, claude's then codex's, as their crates declare them.
///
/// # Panics
///
/// When a crate's manifest does not read, a build defect the tests below catch.
#[must_use]
pub fn agents() -> &'static [AgentDecl] {
    &AGENTS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_crates_manifest_reads_and_names_its_worker_kind() {
        let kinds: Vec<&str> = agents().iter().map(|decl| decl.kind.as_str()).collect();
        assert_eq!(kinds, [afkd_claude::WORKER_KIND, afkd_codex::WORKER_KIND]);
        let paths: Vec<&str> = agents().iter().map(|decl| decl.path.as_str()).collect();
        assert_eq!(paths, ["agent:claude", "agent:codex"]);
    }
}

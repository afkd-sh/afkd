//! The `&'static` data a checked program points at, for a program read back from serde.
//!
//! A [`Callee::Std`](crate::ir::Callee::Std) names its function by `&'static str` and a
//! [`Kind::Agent`](crate::ir::Kind::Agent) holds a `&'static AgentDecl`. A deserialised program
//! has to point at `'static` data again, so each distinct string and each distinct declaration
//! is leaked once, the first time it is seen, and every later read of an equal one gets the same
//! reference. A process that reads a program a thousand times leaks no more than one that reads
//! it once.

use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Deserializer};

use crate::agent::AgentDecl;

/// The strings leaked so far, one copy of each.
static STRINGS: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());

/// The declarations leaked so far, one copy of each.
static AGENTS: Mutex<Vec<&'static AgentDecl>> = Mutex::new(Vec::new());

/// `text` as `&'static str`: the one leaked copy of it, made the first time `text` is seen.
#[must_use]
pub fn str(text: &str) -> &'static str {
    let mut seen = STRINGS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(&known) = seen.get(text) {
        return known;
    }
    let leaked: &'static str = Box::leak(text.to_owned().into_boxed_str());
    seen.insert(leaked);
    leaked
}

/// `decl` as `&'static AgentDecl`: the one leaked copy of an equal declaration, made the first
/// time one is seen.
#[must_use]
pub fn agent(decl: AgentDecl) -> &'static AgentDecl {
    let mut seen = AGENTS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(&known) = seen.iter().find(|known| ***known == decl) {
        return known;
    }
    let leaked: &'static AgentDecl = Box::leak(Box::new(decl));
    seen.push(leaked);
    leaked
}

/// `deserialize_with` for a `&'static AgentDecl` field: reads the declaration and interns it.
///
/// # Errors
///
/// The deserializer's own, when the declaration does not read.
pub(crate) fn agent_decl<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<&'static AgentDecl, D::Error> {
    AgentDecl::deserialize(deserializer).map(agent)
}

/// `deserialize_with` for an `Option<&'static AgentDecl>` field.
///
/// # Errors
///
/// The deserializer's own, when the declaration does not read.
pub(crate) fn agent_decl_opt<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<&'static AgentDecl>, D::Error> {
    Ok(Option::<AgentDecl>::deserialize(deserializer)?.map(agent))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A copy of `decl`, read back through `serde_json`.
    fn copy(decl: &AgentDecl) -> AgentDecl {
        serde_json::from_str(&serde_json::to_string(decl).unwrap()).unwrap()
    }

    #[test]
    fn equal_text_is_one_pointer_and_different_text_is_two() {
        let a = str("interned-test-one");
        let b = str(&String::from("interned-test-one"));
        let c = str("interned-test-two");
        assert!(std::ptr::eq(a, b));
        assert!(!std::ptr::eq(a, c));
        assert_eq!(c, "interned-test-two");
    }

    #[test]
    fn equal_decls_are_one_pointer_and_different_decls_are_two() {
        let fixture = crate::agent::fixture();
        let a = agent(copy(&fixture[0]));
        let b = agent(copy(&fixture[0]));
        let c = agent(copy(&fixture[1]));
        assert!(std::ptr::eq(a, b));
        assert!(!std::ptr::eq(a, c));
        assert_eq!(*a, fixture[0]);
        assert_eq!(*c, fixture[1]);
    }

    #[test]
    fn agent_decl_reads_a_serialised_decl_back() {
        let fixture = crate::agent::fixture();
        let text = serde_json::to_string(&fixture[0]).unwrap();
        let mut de = serde_json::Deserializer::from_str(&text);
        let read = agent_decl(&mut de).unwrap();
        assert_eq!(*read, fixture[0]);
        let mut again = serde_json::Deserializer::from_str(&text);
        assert!(std::ptr::eq(read, agent_decl(&mut again).unwrap()));

        let mut some = serde_json::Deserializer::from_str(&text);
        assert!(std::ptr::eq(
            read,
            agent_decl_opt(&mut some).unwrap().unwrap()
        ));
        let mut none = serde_json::Deserializer::from_str("null");
        assert!(agent_decl_opt(&mut none).unwrap().is_none());
    }
}

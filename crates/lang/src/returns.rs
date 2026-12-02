//! The `too-many-returns` lint (reference §16.4): a proc that a config declares, top-level or
//! local, or a proc type alias, returns at most [`MAX_RETURNS`] values, since a call reads
//! them by position (§6.1). Past two they are an anonymous record whose order a caller has to
//! remember, which a struct names.
//!
//! An inline proc and a slot have no name to point at, so they are not reported. A proc type
//! written as a parameter's, a field's or a local's type returns one type (§2.7, §2.14), so
//! only an alias's can reach the limit.

use crate::ast::{AliasDecl, File, Ident, Proc, TypeKind};
use crate::diag::{Diagnostic, Lint};
use crate::proc_walk::{self, ProcVisitor};

/// The most values a proc or a proc type alias returns. Past that, a call's order is a guess.
const MAX_RETURNS: usize = 2;

/// Every proc and proc type alias in `file` that returns more than [`MAX_RETURNS`] values, in
/// source order, each at its name.
#[must_use]
pub(crate) fn check(file: &File) -> Vec<Diagnostic> {
    let mut found = Found(Vec::new());
    proc_walk::walk(file, &mut found);
    found.0
}

/// The findings so far, gathered as the walk reaches each proc and alias.
struct Found(Vec<Diagnostic>);

impl Found {
    /// `` `<name>` returns <n> values, and at most 2 read at a call ``, at the name.
    fn too_many(&mut self, name: &Ident, returns: usize) {
        self.0.push(
            Diagnostic::warning(
                Lint::TooManyReturns,
                name.span,
                format!(
                    "`{}` returns {returns} values, and at most {MAX_RETURNS} read at a call",
                    name.name
                ),
            )
            .hint("return one struct"),
        );
    }
}

impl ProcVisitor for Found {
    fn proc(&mut self, name: &Ident, proc: &Proc) {
        if proc.rets.len() > MAX_RETURNS {
            self.too_many(name, proc.rets.len());
        }
    }

    fn alias(&mut self, name: &Ident, alias: &AliasDecl) {
        if let TypeKind::Proc(sig) = &alias.ty.kind {
            if sig.rets.len() > MAX_RETURNS {
                self.too_many(name, sig.rets.len());
            }
        }
    }
}

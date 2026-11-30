//! The `needless-return` rule (§16.4): a `return` that ends a proc's body, or a branch or
//! arm that ends it, where `afkd fmt` writes the value alone, or nothing for a declared proc
//! that returns nothing (§4.8). The finding is lint's alone: the printer settles which
//! `return`s those are ([`crate::droppable_returns`] tells the same places), and no load, nor
//! a conformance case or a doc fence, raises it.

use crate::diag::{Diagnostic, Lint, Span};
use crate::package::{settle, FileDiagnostic, PackageOrigin, Program};
use crate::printer;

/// The bytes of `return`, which the finding points at.
const RETURN: usize = "return".len();

/// The `needless-return` findings of `program`, ordered by file and where each starts: one per
/// `return` `afkd fmt` takes out, at the `return` itself.
///
/// Only the packages of the config's own tree are read, test files included; a conf pack's
/// files are its user's to read and not to edit, so nothing of theirs is a finding.
#[must_use]
pub fn needless_return_findings(program: &Program) -> Vec<FileDiagnostic> {
    let mut found = Vec::new();
    for package in program.packages.values() {
        if !matches!(package.origin, PackageOrigin::Tree) {
            continue;
        }
        for file in &package.files {
            let text = program.source(file.id).text();
            for span in printer::needless_returns(&file.ast, text) {
                found.push(FileDiagnostic {
                    file: file.id,
                    diagnostic: Diagnostic::warning(
                        Lint::NeedlessReturn,
                        Span::new(span.start, span.start + RETURN),
                        "this return is the body's last value; write the value alone",
                    )
                    .hint("afkd fmt takes it out"),
                });
            }
        }
    }
    settle(&mut found);
    found
}

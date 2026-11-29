//! Naming conventions (reference §1.5): the §16.3 "Names" check that every declared
//! name is written in its case.
//!
//! - **Types and enum members are cased as a type:** a name that starts with a capital and
//!   holds a small letter, `Repo`, `Http_Request`, `HttpRequest`, `Http_request` or
//!   `HTTPRequest`, or is `Ada_Case` with none, `T`. It only has to tell a type from a
//!   constant, `HTTP_REQUEST`, so [`is_type_cased`] asks no more. A type is a struct, an
//!   enum, a schema or a type alias here, and a plugin's handle type where the app reads its
//!   manifest. `Ada_Case` is still the language's own style, and the spelling a hint offers.
//! - **Constants are `UPPER_SNAKE`:** `REPO`, `GIT_WRITES`.
//! - **Everything else declared is `lower_snake`:** procs, definitions (local ones
//!   too), schema instances, parameters, locals, loop variables, struct and schema
//!   fields and every import's `as` name. A package's name is its directory's, which
//!   the loader checks with [`is_package_name`]. A name that binds a value, a parameter, a
//!   local, a loop variable or an arm's binding, may start with one `_`, which says it is
//!   unread on purpose, `_card`; see [`binding_misnaming`].
//!
//! A [`Case`] is the fixed point of its own converter: a name fits it exactly when
//! [`Case::spell`] leaves it as it is, so the hint an error gives always passes the check.
//! Map keys, afkd's enum words, kinds, named arguments and struct literal fields are data
//! or someone else's vocabulary, and are never looked at: [`check`] walks declarations
//! and statements, never expressions. A plugin's enum members and words are no part of an
//! app's file: the manifest reader holds them to `Ada_Case` where it reads the manifest.
//! `_` and reserved words are the resolver's to report, so they are skipped here.

use crate::ast::{
    Block, Body, Decl, DeclValue, Else, Expr, ExprKind, File, ForStmt, Ident, IfStmt, ImportKind,
    Item, MatchStmt, ParallelBody, SettingValue, Stmt, StmtKind,
};
use crate::diag::Diagnostic;
use crate::lexer::is_identifier;
use crate::parser::{is_global_type, type_like};
use crate::resolve::is_reserved_word;

/// One of the three cases a declared name is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Case {
    /// `lower_snake`: every word lower-case.
    Lower,
    /// `UPPER_SNAKE`: every word upper-case.
    Upper,
    /// `Ada_Case`: every word capitalised.
    Ada,
}

impl Case {
    /// The case's name, spelled in itself.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Lower => "lower_snake",
            Self::Upper => "UPPER_SNAKE",
            Self::Ada => "Ada_Case",
        }
    }

    /// `name` converted to this case: its [`words`] recased and joined by `_`, so
    /// `myRepo` is `my_repo`, `MyStruct` is `My_Struct` and `sites` is `SITES`.
    #[must_use]
    pub fn spell(self, name: &str) -> String {
        let words: Vec<String> = words(name)
            .into_iter()
            .map(|word| match self {
                Self::Lower => word.to_ascii_lowercase(),
                Self::Upper => word.to_ascii_uppercase(),
                Self::Ada => {
                    let (first, rest) = word.split_at(1);
                    first.to_ascii_uppercase() + &rest.to_ascii_lowercase()
                }
            })
            .collect();
        words.join("_")
    }

    /// Whether `name` is written in this case.
    #[must_use]
    pub fn fits(self, name: &str) -> bool {
        self.spell(name) == name
    }

    /// `name` spelled in this case, if that spelling can name anything: it starts with a
    /// letter, where `_1` spells `1` and `_` spells nothing.
    #[must_use]
    pub fn fix(self, name: &str) -> Option<String> {
        let fixed = self.spell(name);
        fixed
            .starts_with(|c: char| c.is_ascii_alphabetic())
            .then_some(fixed)
    }
}

/// The words of `name`: its `_`-separated pieces, empty ones dropped, each broken
/// before an upper-case letter that follows a lower-case one (`myRepo`) or that starts
/// a capitalised word after an acronym or a number (`HTTPRequest`, `Http2Request`).
/// `SHA256SUM` and `v2` stay one word.
fn words(name: &str) -> Vec<&str> {
    let mut words = Vec::new();
    for piece in name.split('_').filter(|piece| !piece.is_empty()) {
        let bytes = piece.as_bytes();
        let mut start = 0;
        for i in 1..bytes.len() {
            let (prev, cur) = (bytes[i - 1], bytes[i]);
            let next_lower = bytes.get(i + 1).is_some_and(u8::is_ascii_lowercase);
            let breaks = cur.is_ascii_uppercase()
                && (prev.is_ascii_lowercase()
                    || (prev.is_ascii_uppercase() || prev.is_ascii_digit()) && next_lower);
            if breaks {
                words.push(&piece[start..i]);
                start = i;
            }
        }
        words.push(&piece[start..]);
    }
    words
}

/// What a type's name has to be, the rule a refusal names.
pub(crate) const TYPE_CASE_RULE: &str =
    "a type's name starts with a capital and holds a small letter";

/// Whether `name` is cased as a type's (§1.5), which has only to tell it from a constant's:
/// it reads as a type's, an ASCII capital first and a small letter in it, `Repo`,
/// `Http_request` or `HTTPRequest`, or it is `Ada_Case`, as a lone capital such as `T` is,
/// which is a constant's case too. `HTTP_REQUEST` and `deployTarget` are not.
pub(crate) fn is_type_cased(name: &str) -> bool {
    type_like(name) || Case::Ada.fits(name)
}

/// Whether `name` is written in `PascalCase`: every word capitalised and the words joined with
/// no `_`, which is its `Ada_Case` spelling with the `_`s dropped. `DeployTarget`,
/// `HttpRequest` and `Http2Request` are, and `HTTPRequest`, `deployTarget` and `Deploy_Target`
/// are not. A one-word type name such as `Repo` is both. afkd reads this spelling and never
/// writes it, so it is no [`Case`]: a converter to it would not be its own fixed point, as
/// `x_y` would give `XY`, which reads as one word.
pub(crate) fn is_pascal_case(name: &str) -> bool {
    !name.contains('_') && Case::Ada.spell(name).replace('_', "") == name
}

/// Whether `name` can name a package (§3.1): a `lower_snake` identifier that is not a
/// reserved word.
pub(crate) fn is_package_name(name: &str) -> bool {
    is_identifier(name) && Case::Lower.fits(name) && !is_reserved_word(name)
}

/// The longest value an `Ada_Case` constant's hint quotes as written.
const QUOTED_VALUE: usize = 40;

/// Every declared name of `file`, whose text is `src`, not written in its case, in source
/// order.
#[must_use]
pub fn check(file: &File, src: &str) -> Vec<Diagnostic> {
    let mut names = Names {
        diags: Vec::new(),
        src,
    };
    for import in &file.imports {
        if let Some(alias) = &import.alias {
            let noun = match import.kind {
                ImportKind::Package => "package name",
                ImportKind::Plugin => "plugin name",
                ImportKind::Std => "std package name",
            };
            misnamed(&mut names, alias, noun, Case::Lower);
        }
    }
    for item in &file.items {
        match item {
            Item::Decl(decl) => decl_names(&mut names, decl),
            Item::Daemon(daemon) => body_names(&mut names, &daemon.body),
            Item::Test(test) => block_names(&mut names, &test.body),
        }
    }
    names.diags
}

/// The names found misnamed so far, and the text of the file they are in.
struct Names<'s> {
    diags: Vec<Diagnostic>,
    src: &'s str,
}

/// A declaration's names, top-level or local (§4.4).
fn decl_names(names: &mut Names<'_>, decl: &Decl) {
    let ident = &decl.name;
    match &decl.value {
        DeclValue::Const(value) if type_like(&ident.name) => ada_constant(names, ident, value),
        DeclValue::Const(_) => misnamed(names, ident, "constant", Case::Upper),
        DeclValue::Struct(decl) => {
            type_named(names, ident, "struct");
            // A type parameter is named as a type is (§5.8).
            for param in &decl.type_params {
                type_named(names, param, "type parameter");
            }
            for field in &decl.fields {
                misnamed(names, &field.name, "field", Case::Lower);
            }
        }
        DeclValue::Enum(decl) => {
            type_named(names, ident, "enum");
            for (i, member) in decl.members.iter().enumerate() {
                // One differing only in case from an earlier one is the
                // resolver's, whose hint is to rename one, not to recase it.
                let name = &member.name.name;
                let earlier = &decl.members[..i];
                if !earlier
                    .iter()
                    .any(|m| m.name.name.eq_ignore_ascii_case(name))
                {
                    // Not `type_named`: a member called `result`, `list` or `map`
                    // is a member, and is reported like any other.
                    type_misnamed(names, &member.name, "enum member", "an enum member's name");
                }
            }
        }
        DeclValue::Proc(proc) => {
            misnamed(names, ident, "proc", Case::Lower);
            // A type parameter is named as a type is (§8.7).
            for param in &proc.type_params {
                type_named(names, param, "type parameter");
            }
            for param in &proc.params {
                binding_misnamed(names, &param.name, "parameter");
            }
            block_names(names, &proc.body);
        }
        DeclValue::Def(def) => {
            misnamed(names, ident, def.kind.as_str(), Case::Lower);
            if let Some(body) = &def.body {
                body_names(names, body);
            }
        }
        DeclValue::Schema(decl) => {
            type_named(names, ident, "schema");
            for field in &decl.fields {
                misnamed(names, &field.name, "field", Case::Lower);
                for param in field.slot().iter().flat_map(|slot| &slot.params) {
                    misnamed(names, &param.name, "parameter", Case::Lower);
                }
            }
        }
        // The name's case is the resolver's: a struct's body is a constant, a schema's an
        // instance, which only the header says.
        DeclValue::Instance(decl) => body_names(names, &decl.body),
        DeclValue::Alias(alias) => {
            if is_type_cased(&ident.name) {
                type_named(names, ident, "type alias");
            } else if !is_global_type(&ident.name) {
                // A global type's name is the resolver's, which no declared type may take,
                // and only a proc type with no block names a type under a name not spelled
                // as one.
                blockless_proc(names, ident);
            }
            // A type parameter is named as a type is (§5.12).
            for param in &alias.type_params {
                type_named(names, param, "type parameter");
            }
        }
    }
}

/// `<noun> "<name>" is not cased as a type` for a type declared under `ident`, but for a
/// global type's name, `list`, which the resolver reports as one no declared type may take.
fn type_named(names: &mut Names<'_>, ident: &Ident, noun: &str) {
    if !is_global_type(&ident.name) {
        type_misnamed(names, ident, noun, "a type's name");
    }
}

/// `<noun> "<name>" is not cased as a type` if `ident` is not [`is_type_cased`], its hint
/// naming the rule of `subject` and the name's `Ada_Case` spelling, which always passes it.
/// `_` and reserved words are the resolver's to report.
fn type_misnamed(names: &mut Names<'_>, ident: &Ident, noun: &str, subject: &str) {
    let name = ident.name.as_str();
    if name == "_" || is_reserved_word(name) || is_type_cased(name) {
        return;
    }
    let rule = format!("{subject} starts with a capital and holds a small letter");
    let hint = match Case::Ada.fix(name) {
        Some(fixed) => format!("{rule}: rename it to \"{fixed}\""),
        None => format!("{rule}: start it with a letter"),
    };
    names.diags.push(
        Diagnostic::error(
            ident.span,
            format!("{noun} \"{name}\" is not cased as a type"),
        )
        .hint(hint),
    );
}

/// `constant "<name>" is not UPPER_SNAKE` for a constant named as a type is, `Step ::
/// retry`: such a name declares a type alias (§5.12), and its value is not a type. The hint
/// writes the constant, quoting a short value of one line and eliding any other.
fn ada_constant(names: &mut Names<'_>, ident: &Ident, value: &Expr) {
    let name = ident.name.as_str();
    if is_reserved_word(name) {
        return;
    }
    let quoted = names
        .src
        .get(value.span.start..value.span.end)
        .filter(|text| text.len() <= QUOTED_VALUE && !text.contains('\n'));
    let spelling = if is_pascal_case(name) && !Case::Ada.fits(name) {
        "a PascalCase"
    } else {
        "an Ada_Case"
    };
    let value = quoted.unwrap_or("its value");
    let note = format!("{spelling} name declares a type alias, and {value} is not a type");
    let upper = Case::Upper.spell(name);
    names.diags.push(
        Diagnostic::error(
            ident.span,
            format!("constant \"{name}\" is not {}", Case::Upper.label()),
        )
        .note(note)
        .hint(format!("write {upper} :: {}", quoted.unwrap_or("…"))),
    );
}

/// `proc "<name>" has no block` for a proc type with no block under a name not spelled as a
/// type's: a proc needs one, and a type alias is `Ada_Case` (§5.12).
fn blockless_proc(names: &mut Names<'_>, ident: &Ident) {
    let name = ident.name.as_str();
    if name == "_" || is_reserved_word(name) {
        return;
    }
    let alias = Case::Ada.fix(name).unwrap_or_else(|| "Name".to_owned());
    names.diags.push(
        Diagnostic::error(ident.span, format!("proc \"{name}\" has no block")).hint(format!(
            "a proc needs a block, and a type alias is Ada_Case: {alias} :: proc(…)"
        )),
    );
}

fn body_names(names: &mut Names<'_>, body: &Body) {
    for setting in &body.settings {
        match &setting.value {
            SettingValue::Slot(slot) => {
                for param in &slot.params {
                    binding_misnamed(names, &param.name, "parameter");
                }
                block_names(names, &slot.body);
            }
            SettingValue::Block(block) => block_names(names, block),
            SettingValue::Body(body) => body_names(names, body),
            SettingValue::Expr(_) | SettingValue::Jitter { .. } => {}
        }
    }
}

fn for_names(names: &mut Names<'_>, stmt: &ForStmt) {
    for bind in &stmt.head.binds {
        binding_misnamed(names, bind, "loop variable");
    }
    block_names(names, &stmt.body);
}

fn block_names(names: &mut Names<'_>, block: &Block) {
    for stmt in &block.stmts {
        stmt_names(names, stmt);
    }
}

fn stmt_names(names: &mut Names<'_>, stmt: &Stmt) {
    for value in stmt.exprs() {
        expr_names(names, value);
    }
    match &stmt.kind {
        StmtKind::Let { name, .. } => binding_misnamed(names, name, "local"),
        StmtKind::LetMany { names: locals, .. } => {
            for bound in locals {
                binding_misnamed(names, &bound.name, "local");
            }
        }
        StmtKind::If(stmt) => if_names(names, stmt),
        StmtKind::Match(stmt) => match_names(names, stmt),
        StmtKind::For(stmt) => for_names(names, stmt),
        StmtKind::Parallel { body, .. } => parallel_names(names, body),
        StmtKind::With { body: block, .. }
        | StmtKind::Jailed { body: block, .. }
        | StmtKind::Block(block) => block_names(names, block),
        StmtKind::Decl(decl) => decl_names(names, decl),
        StmtKind::Assign { .. }
        | StmtKind::AssignMany { .. }
        | StmtKind::Return(_)
        | StmtKind::Break
        | StmtKind::Continue
        | StmtKind::Expr(_)
        | StmtKind::Shell(_) => {}
    }
}

/// The names declared in the blocks of each `if`, `match` or `with` value in `expr`.
fn expr_names(names: &mut Names<'_>, expr: &Expr) {
    match &expr.kind {
        ExprKind::If(stmt) => if_names(names, stmt),
        ExprKind::Match(stmt) => match_names(names, stmt),
        ExprKind::With(with) => block_names(names, &with.body),
        ExprKind::Jailed(jailed) => block_names(names, &jailed.body),
        ExprKind::Parallel(parallel) => parallel_names(names, &parallel.body),
        ExprKind::Proc(proc) => {
            for param in &proc.params {
                binding_misnamed(names, &param.name, "parameter");
            }
            block_names(names, &proc.body);
        }
        _ => {}
    }
    for inner in expr.subexprs() {
        expr_names(names, inner);
    }
}

/// The names declared in the branches of a `parallel`, a statement or a value.
fn parallel_names(names: &mut Names<'_>, body: &ParallelBody) {
    match body {
        ParallelBody::Block(block) => block_names(names, block),
        ParallelBody::For(stmt) => for_names(names, stmt),
    }
}

fn match_names(names: &mut Names<'_>, stmt: &MatchStmt) {
    for arm in &stmt.arms {
        for name in arm.pattern.bindings() {
            binding_misnamed(names, name, "local");
        }
        if let Some(guard) = &arm.guard {
            expr_names(names, guard);
        }
        stmt_names(names, &arm.body);
    }
}

fn if_names(names: &mut Names<'_>, stmt: &IfStmt) {
    block_names(names, &stmt.then);
    match &stmt.else_ {
        Some(Else::If(next)) => if_names(names, next),
        Some(Else::Block(block)) => block_names(names, block),
        None => {}
    }
}

/// `<noun> "<name>" is not <Case>` if `ident` is not written in `case`, with the name
/// converted to it for the hint. `_` and reserved words are the resolver's to report.
fn misnamed(names: &mut Names<'_>, ident: &Ident, noun: &str, case: Case) {
    names.diags.extend(misnaming(ident, noun, case));
}

/// [`misnamed`] for a name that binds a value: a parameter, a local, a loop variable or an
/// arm's binding. It may start with one `_`, which says it is unread on purpose (§1.5).
fn binding_misnamed(names: &mut Names<'_>, ident: &Ident, noun: &str) {
    names.diags.extend(binding_misnaming(ident, noun));
}

/// The error [`binding_misnamed`] gives for `ident`, if it gives one: the name is
/// `lower_snake`, with one `_` before it or none, and the hint keeps the `_`, so `_Card` is
/// to be `_card` and `__card` is to be `_card`. A bare `_` is the resolver's.
pub(crate) fn binding_misnaming(ident: &Ident, noun: &str) -> Option<Diagnostic> {
    let name = ident.name.as_str();
    let Some(rest) = name.strip_prefix('_') else {
        return misnaming(ident, noun, Case::Lower);
    };
    let starts_with_letter = rest.starts_with(|c: char| c.is_ascii_alphabetic());
    if rest.is_empty() || is_reserved_word(name) || (starts_with_letter && Case::Lower.fits(rest)) {
        return None;
    }
    let hint = match Case::Lower.fix(rest) {
        Some(fixed) => format!("rename it to \"_{fixed}\""),
        None => "start it with a letter after the `_`".to_owned(),
    };
    Some(
        Diagnostic::error(
            ident.span,
            format!("{noun} \"{name}\" is not {}", Case::Lower.label()),
        )
        .hint(hint),
    )
}

/// The error [`misnamed`] gives for `ident`, if it gives one. The resolver asks it for
/// the last arm's word that binds the whole value (§4.14), which only it knows binds.
pub(crate) fn misnaming(ident: &Ident, noun: &str, case: Case) -> Option<Diagnostic> {
    let name = ident.name.as_str();
    if name == "_" || is_reserved_word(name) || case.fits(name) {
        return None;
    }
    let hint = match case.fix(name) {
        Some(fixed) => format!("rename it to \"{fixed}\""),
        None => "start it with a letter".to_owned(),
    };
    Some(
        Diagnostic::error(
            ident.span,
            format!("{noun} \"{name}\" is not {}", case.label()),
        )
        .hint(hint),
    )
}

#[cfg(test)]
mod tests {
    use super::{binding_misnaming, is_pascal_case, is_type_cased, Case};
    use crate::ast::Ident;
    use crate::diag::Span;
    use proptest::prelude::*;

    /// The message and hint of the error a parameter called `name` gets, if it gets one.
    fn binding(name: &str) -> Option<(String, String)> {
        let ident = Ident {
            name: name.to_owned(),
            span: Span::new(0, name.len()),
        };
        binding_misnaming(&ident, "parameter").map(|d| (d.message, d.labels[0].message.clone()))
    }

    #[test]
    fn a_binding_may_start_with_one_underscore() {
        for name in ["card", "_card", "_my_card", "_", "_v2", "http2"] {
            assert_eq!(binding(name), None, "{name}");
        }
        for (name, fixed) in [
            ("Card", "card"),
            ("_Card", "_card"),
            ("__card", "_card"),
            ("_myCard", "_my_card"),
            ("_card_", "_card"),
        ] {
            let (message, hint) = binding(name).unwrap_or_else(|| panic!("{name} is refused"));
            assert_eq!(message, format!("parameter \"{name}\" is not lower_snake"));
            assert_eq!(hint, format!("rename it to \"{fixed}\""));
        }
        let (_, hint) = binding("_1").expect("`_1` is refused");
        assert_eq!(hint, "start it with a letter after the `_`");
    }

    #[test]
    fn spell_converts_each_case() {
        let cases = [
            (Case::Lower, "myRepo", "my_repo"),
            (Case::Ada, "MyStruct", "My_Struct"),
            (Case::Ada, "on_fail", "On_Fail"),
            (Case::Upper, "sites", "SITES"),
            (Case::Ada, "repo_info", "Repo_Info"),
            (Case::Ada, "HTTPRequest", "Http_Request"),
            (Case::Lower, "HTTPRequest", "http_request"),
            (Case::Ada, "Http2Request", "Http2_Request"),
            (Case::Upper, "SHA256SUM", "SHA256SUM"),
            (Case::Lower, "sha256sum", "sha256sum"),
            (Case::Lower, "v2", "v2"),
            (Case::Upper, "gitWrites", "GIT_WRITES"),
            (Case::Lower, "__init__", "init"),
            (Case::Lower, "_1", "1"),
            (Case::Ada, "REPO", "Repo"),
            (Case::Lower, "GIT_WRITES", "git_writes"),
            (Case::Lower, "IPv6", "i_pv6"),
            (Case::Lower, "_", ""),
        ];
        for (case, name, spelled) in cases {
            assert_eq!(case.spell(name), spelled, "{case:?} of {name}");
        }
    }

    #[test]
    fn fits_only_its_own_spelling() {
        for name in ["repo", "my_repo", "v2", "sha256sum", "http2_request"] {
            assert!(Case::Lower.fits(name), "{name}");
        }
        for name in ["REPO", "GIT_WRITES", "TRIES", "SHA256SUM"] {
            assert!(Case::Upper.fits(name), "{name}");
        }
        for name in ["Repo", "My_Struct", "Http2_Request", "Pull_Request", "T"] {
            assert!(Case::Ada.fits(name), "{name}");
        }
        for name in ["myRepo", "_tmp", "tmp_", "my__repo", "Repo", "a_B"] {
            assert!(!Case::Lower.fits(name), "{name}");
        }
        for name in ["sites", "Sites", "GIT__WRITES", "_REPO"] {
            assert!(!Case::Upper.fits(name), "{name}");
        }
        for name in ["repo", "REPO", "MyStruct", "Repo_info", "HTTP_Request"] {
            assert!(!Case::Ada.fits(name), "{name}");
        }
    }

    #[test]
    fn pascal_case_is_capitalised_words_with_no_underscore() {
        for name in [
            "DeployTarget",
            "HttpRequest",
            "Http2Request",
            "DeployTargetV2",
            "Ab",
        ] {
            assert!(is_pascal_case(name), "{name} is PascalCase");
        }
        for name in [
            "Repo_Info",
            "Deploy_target",
            "HTTPRequest",
            "deployTarget",
            "XY",
            "DEPLOY",
            "_Deploy",
            "Deploy_",
        ] {
            assert!(!is_pascal_case(name), "{name} is not PascalCase");
        }
    }

    #[test]
    fn a_type_is_cased_by_a_capital_and_a_small_letter() {
        for name in [
            "Repo",
            "Http_Request",
            "HttpRequest",
            "Http_request",
            "HTTP_request",
            "HTTPRequest",
            "T",
            "T2",
            "Ok",
        ] {
            assert!(is_type_cased(name), "{name} is cased as a type");
        }
        for name in ["HTTP_REQUEST", "HTTPREQUEST", "repo", "deployTarget", "_1"] {
            assert!(!is_type_cased(name), "{name} is not cased as a type");
        }
    }

    proptest! {
        /// A name's `Ada_Case` spelling, the hint a type's name is offered, is cased as a
        /// type whenever it is a name at all, so the hint always passes the check.
        #[test]
        fn an_ada_case_fix_is_cased_as_a_type(name in "[A-Za-z_][A-Za-z0-9_]{0,12}") {
            if let Some(fixed) = Case::Ada.fix(&name) {
                prop_assert!(is_type_cased(&fixed), "{} is cased as a type", fixed);
            }
        }

        /// A `PascalCase` name's `Ada_Case` spelling fits `Ada_Case` and is the name with a
        /// `_` between its words.
        #[test]
        fn a_pascal_case_name_spells_into_ada_case(name in "([A-Z][a-z][a-z0-9]{0,4}){1,4}") {
            prop_assert!(is_pascal_case(&name), "{} is PascalCase", name);
            let ada = Case::Ada.spell(&name);
            prop_assert!(Case::Ada.fits(&ada), "{} fits Ada_Case", ada);
            prop_assert_eq!(ada.replace('_', ""), name);
        }

        /// The hint and the check agree: a converted name converts to itself, so it
        /// fits its case whenever it is a name at all.
        #[test]
        fn spell_is_a_fixed_point(name in "[A-Za-z_][A-Za-z0-9_]{0,12}") {
            for case in [Case::Lower, Case::Upper, Case::Ada] {
                let spelled = case.spell(&name);
                prop_assert_eq!(case.spell(&spelled), spelled.clone());
                if let Some(fixed) = case.fix(&name) {
                    prop_assert!(case.fits(&fixed));
                }
            }
        }
    }
}

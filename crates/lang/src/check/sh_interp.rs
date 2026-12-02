//! The `sh-interpolation` rule (reference §4.10, §14.2, §16.4). `sh` runs its string as the
//! shell reads it, so a `#{…}` in it pastes its value into the command unquoted, where the
//! same `#{…}` on a `$` line passes it as exactly one argument. The rule warns at each `#{…}`
//! of a string written in an `sh` call. Moving the string into a local changes nothing, so it
//! also warns at the call for each `:=` local the call runs that is given a `#{…}`: by its
//! `:=`, by an `=` anywhere in its body, or through a `#{local}` of another such local, and
//! through other locals and rings of them. Parameters, fields, what a call returns and the
//! rest are commands held as data, which is what `sh` is for, and are not followed.
//!
//! A `#{name}` is followed as the local `name` where `name` is a `:=` local given a `#{…}`,
//! and it pastes where it is not. In the call's own string, `#{name}` reads a local that
//! is followed, and a `#{name}` whose local is given no `#{…}` is a paste of its own, like
//! any other `#{…}`. Inside another local's value, `#{name}` reads a local only when every
//! `:=` and `=` of `name` gives it a string literal, so a command built up by
//! `cmd = "#{cmd} …"` is followed and a local holding data, as in `b := branch`, is a paste.
//!
//! A `#{…}` is not a paste where its value is read from the source alone, the same on every
//! machine: a constant (§5.2), a local constant (§5.4) or a `pkg.NAME`, or a string literal
//! built only of those, followed through the constants each is declared from. The value
//! must be non-empty and hold only ASCII letters, digits, `-`, `_`, `.`, `/` and `:`. The
//! rule reads the constants' declarations and never [`Checker::load_value`], which reads
//! the linting machine's `env.get` and what a call gave at load: a constant whose
//! declaration reads `env.get(…)` or a call such as `os.hostname()` still warns, as such a
//! call written inline does, since the daemon's environment can differ from lint's. A safe
//! `#{…}` stays among the call's pieces, so a hint still writes it, and a local given only
//! safe `#{…}` is given nothing.
//!
//! The hint writes the safe form where it runs the same command: for a call that writes no
//! options, the call as a `$` line, each `#{…}` written inside shell quotes lifted out of
//! them, since a `$` line quotes it as a word of its own; for a call that writes options,
//! which a `$` line takes none of, and for a local built up by `cmd = "#{cmd} …"` in
//! straight-line code, the `exec` list of its words with those options. Where none spells
//! the same command, it names the safe form without writing it.
//!
//! Following a local reads one index of its body's assignments, built once per body, and
//! each local is followed once in a load: the locals a local reaches are walked depth first
//! on a stack of their own, and a ring of locals that reach one another is cached whole,
//! since each of them is given what all of them are given (Tarjan's lowlink bookkeeping). A
//! local that reaches no other local is cached without a walk. A local's hint is built only
//! for a local that warns, on the first call that warns at it, and kept for the rest.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use std::rc::Rc;

use super::{block_assignments, key, mut_places, strip_parens, Checker, Declared, Local, Scope};
use crate::ast::{
    self, Arg, AssignOp, Block, DeclValue, Expr, ExprKind, Member, Stmt, StmtKind, StrPart,
};
use crate::consts::{self, Value};
use crate::diag::{Diagnostic, Lint, Span};
use crate::dollar;
use crate::lexer::{is_identifier, lex, reads_back_as_a_dollar_line, TokenKind};
use crate::package::FileId;
use crate::resolve::{flatten, member_key, Target};
use crate::suggest::{cut_to, snippet};
use crate::types::{Signature, Type};

/// The most characters of code a hint writes, so a file of huge commands cannot make a
/// load's hints grow with the product of their sizes.
const HINT_CHARS: usize = 200;

/// The hint for a command no `$` line or `exec` list spells the same way.
const ENV_HINT: &str = "pass each value in env, as in env={ NAME: value }, and read it in the \
                        command as \"$NAME\"";

/// The characters a word outside shell quotes may hold for its `exec` item to be the word
/// itself, beside every letter and digit, and every character that is not ASCII.
const PLAIN: &str = "_./:@%+,-=";

/// The characters a value known from the source may hold, beside the ASCII letters and
/// digits, for its `#{…}` to paste nothing the shell reads as more than a word.
const SAFE: &str = "-_./:";

/// How many constants deep [`Checker::safe_leaf`] follows a constant's declaration, which
/// also ends a ring of constants that read one another.
const SAFE_DEPTH: usize = 32;

/// Whether `text` is not empty and holds only ASCII letters, digits and [`SAFE`] characters.
/// The empty string is not safe: `sh` drops an empty word that a `$` line keeps.
fn is_safe_text(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || SAFE.contains(c))
}

/// A code body's `:=` locals and assignments, indexed once, so following a local is a
/// lookup and a binary search, never a scan of the statements around it.
#[derive(Debug, Default)]
pub(super) struct BodyIndex<'a> {
    /// Each assigning statement, under the name its target is rooted at, by where it starts.
    assigns: HashMap<&'a str, Vec<Assigned<'a>>>,
    /// Each `:=` that is a statement of a block, by its name's span.
    lets: HashMap<Span, Let<'a>>,
    /// The first `:=` of each name in each block, by the name and the block's span, as its
    /// name's span.
    top_lets: HashMap<(&'a str, Span), Span>,
    /// The names that are commands held as strings: every `:=` of the name in the body is
    /// given a string literal, and every later assignment is a `=` of one or a
    /// `name = "#{name}…"`. A `#{name}` of one is followed inside another local's value.
    commands: HashSet<&'a str>,
    /// The names a `:=` or an assignment gives anything else, which are not commands.
    others: HashSet<&'a str>,
}

/// An assigning statement, as [`BodyIndex::assigns`] keeps it.
#[derive(Debug)]
struct Assigned<'a> {
    /// The statement.
    at: Span,
    /// What it does to the name its target is rooted at.
    change: Change<'a>,
    /// The span of the block it is a statement of, `None` for a `match` arm's statement.
    block: Option<Span>,
}

/// What an assigning statement does to the name its target is rooted at.
#[derive(Debug, Clone, Copy)]
enum Change<'a> {
    /// `name = value`.
    Set(&'a Expr),
    /// `name = "#{name}…"`: the string literal, whose first part reads what the name holds.
    Add(&'a Expr),
    /// `name` among a destructuring's targets, or written with an `<op>=` that is reported.
    Other,
    /// An assignment to a field or an item of it.
    Part,
}

/// A `:=` local, as [`BodyIndex::lets`] keeps it.
#[derive(Debug)]
struct Let<'a> {
    name: &'a str,
    value: &'a Expr,
    /// The `:=` statement.
    at: Span,
    /// The block it is a statement of.
    block: Span,
}

impl Let<'_> {
    /// The statements after it in its block, where it is given its other values.
    fn rest(&self) -> Span {
        Span::new(self.at.end, self.block.end.max(self.at.end))
    }
}

impl<'a> BodyIndex<'a> {
    /// The index of `body`, built in one walk of its statements.
    fn new(body: &'a Block) -> Self {
        // Room for the body's own `:=` locals, which a long body holds by the thousand.
        let locals = body
            .stmts
            .iter()
            .filter(|stmt| matches!(stmt.kind, StmtKind::Let { .. }))
            .count();
        let mut index = Self {
            lets: HashMap::with_capacity(locals),
            top_lets: HashMap::with_capacity(locals),
            ..Self::default()
        };
        let _ = block_assignments(body, &mut |stmt, block| {
            index.record(stmt, block);
            ControlFlow::<()>::Continue(())
        });
        for entries in index.assigns.values_mut() {
            entries.sort_by_key(|entry| entry.at.start);
        }
        let others = std::mem::take(&mut index.others);
        index.commands.retain(|name| !others.contains(name));
        index
    }

    fn record(&mut self, stmt: &'a Stmt, block: Option<&'a Block>) {
        match &stmt.kind {
            StmtKind::Let { name, value, .. } => {
                // A `:=` of a `match` arm is no block's, and its name is not a command.
                if block.is_some() && is_string_literal(value) {
                    self.commands.insert(&name.name);
                } else {
                    self.others.insert(&name.name);
                }
                if let Some(block) = block {
                    let local = Let {
                        name: &name.name,
                        value,
                        at: stmt.span,
                        block: block.span,
                    };
                    self.lets.insert(name.span, local);
                    self.top_lets
                        .entry((&name.name, block.span))
                        .or_insert(name.span);
                }
            }
            StmtKind::Assign { target, op, value } => {
                let change = match (&target.kind, op) {
                    // `name = "#{name}…"` adds to what the name holds.
                    (ExprKind::Name(name), AssignOp::Set) if appends_to(value, name) => {
                        Change::Add(value)
                    }
                    (ExprKind::Name(_), AssignOp::Set) => Change::Set(value),
                    (ExprKind::Name(_), AssignOp::Compound { .. }) => Change::Other,
                    _ => Change::Part,
                };
                self.assigned(target, stmt.span, change, block);
            }
            StmtKind::AssignMany { targets, .. } => {
                for target in targets {
                    let change = match target.kind {
                        ExprKind::Name(_) => Change::Other,
                        _ => Change::Part,
                    };
                    self.assigned(target, stmt.span, change, block);
                }
            }
            _ => {}
        }
        // A place a call is passed with `mut` is changed as a destructuring's target is.
        for place in mut_places(stmt) {
            let change = match place.kind {
                ExprKind::Name(_) => Change::Other,
                _ => Change::Part,
            };
            self.assigned(place, stmt.span, change, block);
        }
    }

    fn assigned(&mut self, target: &'a Expr, at: Span, change: Change<'a>, block: Option<&Block>) {
        let Some(root) = root_name(target).filter(|root| *root != "_") else {
            return;
        };
        match change {
            Change::Set(value) | Change::Add(value) if is_string_literal(value) => {}
            Change::Set(_) | Change::Add(_) | Change::Other => {
                self.others.insert(root);
            }
            Change::Part => {}
        }
        self.assigns.entry(root).or_default().push(Assigned {
            at,
            change,
            block: block.map(|block| block.span),
        });
    }

    /// The statements that assign `name`, or a field or an item of it, starting in `range`.
    fn assigned_in(&self, name: &str, range: Span) -> &[Assigned<'a>] {
        let Some(entries) = self.assigns.get(name) else {
            return &[];
        };
        let from = entries.partition_point(|entry| entry.at.start < range.start);
        let to = entries.partition_point(|entry| entry.at.start < range.end);
        &entries[from..to]
    }

    /// The local that `name`, read in a value of `of`'s statement `at`, names, by its
    /// name's span: a `:=` of `of`'s own block before that statement, or a `:=` local the
    /// scope holds that was declared before `of`'s block, which every call `of` is run by
    /// sees alike. `of` itself and the rest are not followed.
    fn resolve(&self, sc: &Scope<'a>, of: &Let<'a>, name: &'a str, at: Span) -> Option<Span> {
        if name == of.name {
            return None;
        }
        if let Some(span) = self.top_lets.get(&(name, of.block)) {
            if self
                .lets
                .get(span)
                .is_some_and(|named| named.at.end <= at.start)
            {
                return Some(*span);
            }
        }
        match sc.local(name) {
            Some(Local {
                declared: Declared::Let { .. },
                span,
                ..
            }) if span.start < of.block.start => Some(*span),
            _ => None,
        }
    }
}

/// What a local an `sh` call runs is given, followed through the locals it reads.
#[derive(Debug)]
pub(super) struct Given<'a> {
    found: Found<'a>,
    /// The span of the local's name, which finds its `:=` in the body's index.
    at: Span,
    /// How it is given its strings, built by the first call that warns at it.
    form: OnceCell<Form>,
}

/// The two earliest `#{…}` a local is given, by their place in the file, each with its
/// source text: the one its note points at, and whether there are more.
#[derive(Debug, Clone, Copy, Default)]
struct Found<'a> {
    first: Option<(Span, &'a str)>,
    second: Option<(Span, &'a str)>,
}

impl<'a> Found<'a> {
    fn add(&mut self, at: Span, text: &'a str) {
        match self.first {
            None => self.first = Some((at, text)),
            Some((first, _)) if first == at => {}
            Some(first) if at.start < first.0.start => {
                self.second = Some(first);
                self.first = Some((at, text));
            }
            Some(_) => match self.second {
                Some((second, _)) if second.start <= at.start => {}
                _ => self.second = Some((at, text)),
            },
        }
    }

    fn merge(&mut self, other: &Self) {
        for (at, text) in [other.first, other.second].into_iter().flatten() {
            self.add(at, text);
        }
    }
}

/// How a local is given its strings, which decides what its hint can write.
#[derive(Debug, Clone)]
enum Form {
    /// By its `:=` alone: the `$` command that runs the same, and the items of the `exec`
    /// list that does, each when one does.
    Fixed {
        command: Option<String>,
        items: Option<String>,
    },
    /// By its `:=` and `cmd = "#{cmd} …"`: the items of the `exec` list that runs the same,
    /// when one does, and where its last such assignment ends, which a call must come after
    /// for that list to hold.
    Built {
        items: Option<String>,
        last_add: usize,
    },
    /// Any other way: by an `=`, a `mut` argument or a destructuring.
    Chosen,
}

/// One [`Checker::given`] walk: depth first over the locals a local reaches, on a stack of
/// its own, since a chain of locals may be as long as the file.
#[derive(Default)]
struct Walk<'a> {
    /// The locals being followed, the one the walk started at first.
    frames: Vec<Frame<'a>>,
    /// The locals followed whose answer waits on a local below them.
    ring: Vec<Span>,
    /// The place in the walk of each local on the ring.
    on_ring: HashMap<Span, usize>,
    /// The place the next local entered takes.
    order: usize,
}

impl<'a> Walk<'a> {
    /// Starts following the local at `at`, which its own statements give `followed`.
    fn enter(&mut self, at: Span, followed: (Found<'a>, Vec<Span>)) {
        let (found, next) = followed;
        self.on_ring.insert(at, self.order);
        self.frames.push(Frame {
            next,
            taken: 0,
            order: self.order,
            low: self.order,
            ring_at: self.ring.len(),
            found,
        });
        self.ring.push(at);
        self.order += 1;
    }
}

/// One local on a [`Walk`].
struct Frame<'a> {
    /// The locals its values read, and how many of them the walk has taken.
    next: Vec<Span>,
    taken: usize,
    /// Its place in the walk, and the lowest place of a local still on the walk's ring it
    /// reaches.
    order: usize,
    low: usize,
    /// Its place on the walk's ring.
    ring_at: usize,
    /// What it and the locals it reaches are given, so far.
    found: Found<'a>,
}

/// A piece of the command a value spells, through parentheses: the parts of a string
/// literal, a bare name, or anything else.
#[derive(Debug, Clone, Copy)]
enum Piece<'a> {
    /// Text of a string literal, escapes resolved.
    Text(&'a str),
    /// A `#{…}` of a string literal, by its expression: a paste.
    Interp(&'a Expr),
    /// A bare value that is a name, with where it is read.
    Name(&'a str, Span),
    /// A `#{name}` the caller's test says reads a local, with the `#{…}`'s expression: it
    /// is followed as a [`Piece::Name`] is.
    Local(&'a str, &'a Expr),
    Other,
}

/// A piece of a command's text: decoded text, or a `#{…}` as its source writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bit<'s> {
    Text(&'s str),
    Interp(&'s str),
}

/// One character of a command's text, or a `#{…}`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Atom<'s> {
    Char(char),
    Interp(&'s str),
}

/// A piece of an `exec` item: text, or a `#{…}` as its source writes it.
enum Part<'s> {
    Text(String),
    Interp(&'s str),
}

impl<'a> Checker<'a> {
    /// §18.3: each `#{…}` of a string `cmd`, the command of an `sh` call bound as `bound`
    /// to `sig`, holds, and each `:=` local it runs that is given one.
    pub(super) fn sh_interpolation(
        &mut self,
        sc: &Scope<'a>,
        cmd: &'a Expr,
        sig: &Signature,
        bound: &[Option<&'a Arg>],
    ) {
        let source = self.program.source(sc.file).text();
        let mut pieces = pieces(cmd, |name| {
            matches!(
                sc.local(name),
                Some(Local {
                    declared: Declared::Let { .. },
                    ..
                })
            )
        });
        // Settle each local the command reads: one given a `#{…}` is followed, and a `#{name}`
        // whose local is given none is a paste of its own, like any other `#{…}`.
        let mut held: Vec<Option<(Span, Rc<Given<'a>>)>> = Vec::with_capacity(pieces.len());
        for piece in &mut pieces {
            let (name, at) = match *piece {
                Piece::Name(name, at) => (name, at),
                Piece::Local(name, value) => (name, interp_span(source, value.span)),
                _ => {
                    held.push(None);
                    continue;
                }
            };
            let given = self
                .run_local(sc, name)
                .filter(|given| given.found.first.is_some());
            if given.is_none() {
                if let Piece::Local(_, value) = *piece {
                    *piece = Piece::Interp(value);
                }
            }
            held.push(given.map(|given| (at, given)));
        }
        // A `#{…}` of a value the source alone gives, safe in a command, pastes nothing to
        // warn at. It stays among the pieces, which the hint of another `#{…}` writes.
        let safe: Vec<bool> = pieces
            .iter()
            .map(|piece| matches!(piece, Piece::Interp(value) if self.safe_constant(sc, value)))
            .collect();
        // The options the call writes, once for the call, where a warning reads them.
        let warns = pieces
            .iter()
            .zip(&held)
            .zip(&safe)
            .any(|((piece, given), safe)| {
                (matches!(piece, Piece::Interp(_)) && !safe) || given.is_some()
            });
        let options = if warns {
            self.written_options(sc.file, sig, bound)
        } else {
            String::new()
        };
        // Make the hint of every `#{…}` written in the call once for the call.
        let mut written: Option<String> = None;
        for ((piece, given), safe) in pieces.iter().zip(held).zip(safe) {
            match *piece {
                Piece::Interp(_) if safe => {}
                Piece::Interp(value) => {
                    let at = interp_span(source, value.span);
                    let hint = written
                        .get_or_insert_with(|| self.written_hint(sc, &pieces, &options))
                        .clone();
                    let text = &source[at.start..at.end];
                    self.interpolation_warning(sc.file, at, text, None, hint);
                }
                Piece::Name(name, _) | Piece::Local(name, _) => {
                    let Some((at, given)) = given else {
                        continue;
                    };
                    let Some((first, text)) = given.found.first else {
                        continue;
                    };
                    let more = if given.found.second.is_some() {
                        ", and more #{…} after it"
                    } else {
                        ""
                    };
                    let note = format!(
                        "{name} is given {} here {}{more}",
                        snippet(text),
                        self.at(sc.file, first)
                    );
                    let Some(index) = self.body_index(sc) else {
                        continue;
                    };
                    let Some(of) = index.lets.get(&given.at) else {
                        continue;
                    };
                    // Built here, for a local that warns, and once for all the calls that run it.
                    let form = given.form.get_or_init(|| self.form(sc, &index, of));
                    // A local's own hint holds only where the call runs it alone.
                    let hint = match form {
                        _ if pieces.len() > 1 => ENV_HINT.to_owned(),
                        Form::Fixed { command, items } => {
                            spelled_hint(&options, command.as_deref(), items.as_deref())
                        }
                        Form::Built {
                            items: Some(items),
                            last_add,
                        } if *last_add <= cmd.span.start => list_hint(&options, items),
                        Form::Built { .. } | Form::Chosen => format!(
                            "build {name} as a list, adding items with list.push(mut {name}, …), \
                             and run it with exec({name}), which passes each item as one argument"
                        ),
                    };
                    self.interpolation_warning(sc.file, at, text, Some(note), hint);
                }
                Piece::Text(_) | Piece::Other => {}
            }
        }
    }

    /// Whether the `#{…}` of `expr`, read in `sc`, has a value the source alone gives, the
    /// same on every machine, that is safe in a command: not empty, and only ASCII letters,
    /// digits and [`SAFE`] characters (§5.2, §5.4).
    fn safe_constant(&self, sc: &Scope<'a>, expr: &Expr) -> bool {
        consts::load_time_value(expr, &|e| self.safe_leaf(sc.file, Some(sc), e, 0))
            .and_then(|value| value.interp_text())
            .is_some_and(|text| is_safe_text(&text))
    }

    /// The value of `expr`, read in `file`, that is not built from literals: a top-level
    /// constant or a local constant named bare, or a `pkg.NAME`, each by the expression it
    /// is declared with, followed through this same leaf. The stored value of a constant
    /// does not tell where it came from, so it is never read: `env.get(…)`, a call of any
    /// kind, a local, a parameter and a field give no value, and a constant that reads one
    /// gives none either, so the verdict is the same on every machine. `sc` is the scope
    /// `expr` is written in, `None` inside a declaration.
    fn safe_leaf(
        &self,
        file: FileId,
        sc: Option<&Scope<'a>>,
        expr: &Expr,
        depth: usize,
    ) -> Option<Value> {
        // A chain of constants past the bound, or a ring of them, gives no value, and a load
        // past its read bound copies no more (§4.1).
        if depth >= SAFE_DEPTH || self.reads.is_past() {
            return None;
        }
        let (decl_file, decl): (FileId, &ast::Decl) = match &expr.kind {
            ExprKind::Name(name) if sc.is_none_or(|sc| sc.local(name).is_none()) => {
                match self.lookup(file, name, expr.span)? {
                    Target::Decl { decl, .. } => (self.sites.get(&key(decl))?.file, decl),
                    _ => return None,
                }
            }
            ExprKind::Field { .. } => {
                let (root, members) = flatten(expr);
                let ExprKind::Name(name) = &root.kind else {
                    return None;
                };
                let ([(member, _)], true) = (
                    members.as_slice(),
                    sc.is_none_or(|sc| sc.local(name).is_none()),
                ) else {
                    return None;
                };
                let Target::Package(pkg) = self.lookup(file, name, root.span)? else {
                    return None;
                };
                let declared = self
                    .resolved
                    .packages
                    .get(pkg)?
                    .names
                    .get(&member_key(member))?;
                (declared.file, declared.decl)
            }
            _ => return None,
        };
        let DeclValue::Const(declared) = &decl.value else {
            return None;
        };
        consts::load_time_value(declared, &|e| self.safe_leaf(decl_file, None, e, depth + 1))
    }

    /// The hint of each `#{…}` written in a call whose command is `pieces` and whose options
    /// are written `options`: the `$` line that runs the same when it writes none, else the
    /// `exec` list that does, when one does.
    fn written_hint(&self, sc: &Scope<'a>, pieces: &[Piece<'a>], options: &str) -> String {
        let source = self.program.source(sc.file).text();
        let bits: Option<Vec<Bit<'_>>> = pieces.iter().map(|piece| bit(source, piece)).collect();
        let Some(bits) = bits else {
            return ENV_HINT.to_owned();
        };
        let command = dollar_command(&bits).map(|command| cut_to(&command, HINT_CHARS));
        let items =
            exec_items(&bits, |name| is_str(sc, name)).map(|items| cut_to(&items, HINT_CHARS));
        spelled_hint(options, command.as_deref(), items.as_deref())
    }

    /// What the `:=` local `name`, run by an `sh` call, is given; `None` when `name` is no
    /// such local, or one outside the body the walk is in, which is not followed.
    fn run_local(&mut self, sc: &Scope<'a>, name: &str) -> Option<Rc<Given<'a>>> {
        let Some(Local {
            declared: Declared::Let { .. },
            span,
            ..
        }) = sc.local(name)
        else {
            return None;
        };
        let local = *span;
        let index = self.body_index(sc)?;
        self.given(sc, &index, local)
    }

    /// The `sh-interpolation` warning at `at` for the `#{…}` `text`, with its note and hint.
    fn interpolation_warning(
        &mut self,
        file: FileId,
        at: Span,
        text: &str,
        note: Option<String>,
        hint: String,
    ) {
        let message = format!("sh pastes {} into the command unquoted", snippet(text));
        let mut warning = Diagnostic::warning(Lint::ShInterpolation, at, message);
        if let Some(note) = note {
            warning = warning.note(note);
        }
        self.push(file, warning.hint(hint));
    }

    /// The named arguments of a call bound as `bound` to `sig`, its command aside, as the
    /// call writes them, in written order and joined by `, `; one written over several
    /// lines is `name=…`.
    fn written_options(&self, file: FileId, sig: &Signature, bound: &[Option<&'a Arg>]) -> String {
        let mut written: Vec<(&str, &Arg)> = sig
            .params
            .iter()
            .zip(bound)
            .filter(|(param, _)| param.name != "cmd")
            .filter_map(|(param, arg)| Some((param.name.as_str(), (*arg)?)))
            .collect();
        written.sort_by_key(|(_, arg)| arg.span.start);
        let written: Vec<String> = written
            .into_iter()
            .map(|(name, arg)| match self.text(file, arg.span) {
                text if text.contains('\n') => format!("{name}=…"),
                text => text.to_owned(),
            })
            .collect();
        cut_to(&written.join(", "), HINT_CHARS)
    }

    /// The index of the code body the walk is in, built on its first use; `None` outside a
    /// body.
    fn body_index(&mut self, sc: &Scope<'a>) -> Option<Rc<BodyIndex<'a>>> {
        let body = sc.body?;
        let index = self
            .sh_bodies
            .entry((sc.file, body.span))
            .or_insert_with(|| Rc::new(BodyIndex::new(body)));
        Some(Rc::clone(index))
    }

    /// What the `:=` local whose name is at `local` is given, followed through every local it
    /// reaches and cached with each of them; `None` when `index` does not hold it, so it is
    /// not followed.
    fn given(
        &mut self,
        sc: &Scope<'a>,
        index: &BodyIndex<'a>,
        local: Span,
    ) -> Option<Rc<Given<'a>>> {
        let file = sc.file;
        if let Some(given) = self.sh_locals.get(&(file, local)) {
            return Some(Rc::clone(given));
        }
        let of = index.lets.get(&local)?;
        let (found, next) = self.follow(sc, index, of);
        if next.is_empty() {
            // A local that reaches no local needs no walk.
            let given = Rc::new(Given {
                found,
                at: local,
                form: OnceCell::new(),
            });
            self.sh_locals.insert((file, local), Rc::clone(&given));
            return Some(given);
        }
        let mut walk = Walk::default();
        walk.enter(local, (found, next));
        while let Some(top) = walk.frames.last_mut() {
            if let Some(&next) = top.next.get(top.taken) {
                top.taken += 1;
                if let Some(given) = self.sh_locals.get(&(file, next)) {
                    top.found.merge(&given.found);
                } else if let Some(&at) = walk.on_ring.get(&next) {
                    top.low = top.low.min(at);
                } else if let Some(of) = index.lets.get(&next) {
                    walk.enter(next, self.follow(sc, index, of));
                }
                continue;
            }
            let done = walk.frames.pop().expect("the walk's top frame");
            // A local that reaches no local above it on the ring closes a ring of its own:
            // each local on it reaches every other, so each is given what all are.
            if done.low == done.order {
                for at in walk.ring.drain(done.ring_at..) {
                    walk.on_ring.remove(&at);
                    let given = Given {
                        found: done.found,
                        at,
                        form: OnceCell::new(),
                    };
                    self.sh_locals.insert((file, at), Rc::new(given));
                }
            }
            if let Some(parent) = walk.frames.last_mut() {
                parent.low = parent.low.min(done.low);
                parent.found.merge(&done.found);
            }
        }
        self.sh_locals.get(&(file, local)).map(Rc::clone)
    }

    /// What local `of` is given by its own statements: their `#{…}` and the locals their
    /// values read.
    fn follow(
        &self,
        sc: &Scope<'a>,
        index: &BodyIndex<'a>,
        of: &Let<'a>,
    ) -> (Found<'a>, Vec<Span>) {
        let source = self.program.source(sc.file).text();
        let mut values = vec![(of.at, of.value)];
        for assigned in index.assigned_in(of.name, of.rest()) {
            if let Change::Set(value) | Change::Add(value) = assigned.change {
                values.push((assigned.at, value));
            }
        }
        let mut found = Found::default();
        let mut next = Vec::new();
        // A `#{name}` reads a local only where `name` is `of` itself or a command, a local
        // given nothing but string literals; any other `#{…}` is a paste.
        let local = |name: &str| name == of.name || index.commands.contains(name);
        for &(at, value) in &values {
            for piece in pieces(value, local) {
                match piece {
                    Piece::Interp(value) if self.safe_constant(sc, value) => {}
                    Piece::Interp(value) => {
                        let span = interp_span(source, value.span);
                        found.add(span, &source[span.start..span.end]);
                    }
                    Piece::Name(name, _) | Piece::Local(name, _) => {
                        next.extend(index.resolve(sc, of, name, at));
                    }
                    Piece::Text(_) | Piece::Other => {}
                }
            }
        }
        (found, next)
    }

    /// How local `of` is given its strings, which decides what its hint can write. Built
    /// only for a local that warns.
    fn form(&self, sc: &Scope<'a>, index: &BodyIndex<'a>, of: &Let<'a>) -> Form {
        let source = self.program.source(sc.file).text();
        let rest = of.rest();
        // Each value with whether it is a `name = "#{name}…"`, whose first `#{…}` is the name
        // reading itself.
        let mut values = vec![(of.at, of.value, false)];
        let mut chosen = false;
        let mut adds_inline = true;
        let mut last_add = None;
        for assigned in index.assigned_in(of.name, rest) {
            match assigned.change {
                Change::Set(value) => {
                    chosen = true;
                    values.push((assigned.at, value, false));
                }
                Change::Add(value) => {
                    adds_inline &= assigned.block == Some(of.block);
                    last_add = last_add.max(Some(assigned.at.end));
                    values.push((assigned.at, value, true));
                }
                Change::Other => chosen = true,
                Change::Part => {}
            }
        }
        // Spell the values' text only when each is a string literal whose every `#{…}` reads a
        // name that nothing assigns again, so a hint reading it at the call reads the same.
        // The self-read that opens an added value is dropped: it is the text so far.
        let local = |name: &str| name == of.name || index.commands.contains(name);
        let spelled = |values: &[(Span, &'a Expr, bool)]| -> Option<Vec<Bit<'a>>> {
            let mut out = Vec::new();
            for &(_, value, adds) in values {
                let mut parts = pieces(value, local).into_iter().peekable();
                if adds && matches!(parts.peek(), Some(Piece::Local(name, _)) if *name == of.name) {
                    parts.next();
                }
                for piece in parts {
                    if let Piece::Interp(value) = piece {
                        let stable = read_name(value)
                            .is_some_and(|name| index.assigned_in(name, rest).is_empty());
                        if !stable {
                            return None;
                        }
                    }
                    out.push(bit(source, &piece)?);
                }
            }
            Some(out)
        };
        let items = |bits: &[Bit<'a>]| {
            exec_items(bits, |name| is_str(sc, name)).map(|items| cut_to(&items, HINT_CHARS))
        };
        match last_add {
            _ if chosen => Form::Chosen,
            None => {
                let bits = spelled(&values);
                Form::Fixed {
                    command: bits
                        .as_deref()
                        .and_then(dollar_command)
                        .map(|command| cut_to(&command, HINT_CHARS)),
                    items: bits.as_deref().and_then(items),
                }
            }
            Some(last_add) => {
                let items = adds_inline
                    .then(|| spelled(&values))
                    .flatten()
                    .and_then(|bits| items(&bits));
                Form::Built { items, last_add }
            }
        }
    }
}

/// Whether `name` is a local of `str` type in `sc`, which an `exec` item may name as itself.
fn is_str(sc: &Scope<'_>, name: &str) -> bool {
    is_identifier(name) && sc.local(name).is_some_and(|l| l.ty == Type::String)
}

/// The hint for a command that `command`, a `$` line, or `items`, an `exec` list, spells,
/// each when one does: the `$` line for a call that writes no options, since a `$` line takes
/// none, else the `exec` list with them.
fn spelled_hint(options: &str, command: Option<&str>, items: Option<&str>) -> String {
    if options.is_empty() {
        command.map_or_else(|| ENV_HINT.to_owned(), dollar_hint)
    } else {
        items.map_or_else(|| ENV_HINT.to_owned(), |items| list_hint(options, items))
    }
}

/// The hint that writes a command as the `$` line `command`.
fn dollar_hint(command: &str) -> String {
    format!("write it as a $ line, which passes each #{{…}} as one argument: $ {command}")
}

/// The hint that writes a command as an `exec` call of `items`, with the options `options`.
fn list_hint(options: &str, items: &str) -> String {
    let options = if options.is_empty() {
        String::new()
    } else {
        format!(", {options}")
    };
    format!(
        "build it as a list for exec, which passes each item as one argument: exec([ {items} \
         ]{options})"
    )
}

/// The pieces of the command `value` spells, in written order, through parentheses only:
/// `+` builds no string, so a `+` value is [`Piece::Other`]. A string literal is split into
/// its parts, and a `#{…}` whose expression, through parentheses, is a bare name `local`
/// holds for is a [`Piece::Local`].
fn pieces(value: &Expr, local: impl Fn(&str) -> bool) -> Vec<Piece<'_>> {
    let value = strip_parens(value);
    match &value.kind {
        ExprKind::Str(lit) => lit
            .parts
            .iter()
            .map(|part| match part {
                StrPart::Text(text) => Piece::Text(text),
                StrPart::Interp(expr) => match &strip_parens(expr).kind {
                    ExprKind::Name(name) if local(name) => Piece::Local(name, expr),
                    _ => Piece::Interp(expr),
                },
            })
            .collect(),
        ExprKind::Name(name) => vec![Piece::Name(name, value.span)],
        _ => vec![Piece::Other],
    }
}

/// Whether `value`, through parentheses, is a string literal.
fn is_string_literal(value: &Expr) -> bool {
    matches!(strip_parens(value).kind, ExprKind::Str(_))
}

/// Whether `value`, assigned to `name`, is a string literal whose first part reads `name`:
/// `name = "#{name}…"`.
fn appends_to(value: &Expr, name: &str) -> bool {
    let ExprKind::Str(lit) = &strip_parens(value).kind else {
        return false;
    };
    matches!(lit.parts.first(), Some(StrPart::Interp(first))
        if matches!(&strip_parens(first).kind, ExprKind::Name(n) if n == name))
}

/// The name a target is rooted at: the name itself, or the one its fields and items are
/// read off.
fn root_name(mut target: &Expr) -> Option<&str> {
    loop {
        match &target.kind {
            ExprKind::Name(name) => return Some(name),
            ExprKind::Field { base, .. } | ExprKind::Index { base, .. } => target = base,
            ExprKind::Paren(inner) => target = inner,
            _ => return None,
        }
    }
}

/// The name `value` reads, when it is a name or a name read through fields:
/// `branch`, `run.scratch_dir`.
fn read_name(mut value: &Expr) -> Option<&str> {
    loop {
        match &value.kind {
            ExprKind::Name(name) => return Some(name),
            ExprKind::Field {
                base,
                member: Member::Name(_),
            } => value = base,
            _ => return None,
        }
    }
}

/// The `#{…}` around the interpolated expression at `value` in `source`: back from its start
/// over blanks to the `#{`, and on past its end over blanks to the `}`; `value` itself when
/// either is not there.
fn interp_span(source: &str, value: Span) -> Span {
    let blank = [' ', '\t'];
    let before = source[..value.start].trim_end_matches(blank);
    let after = &source[value.end..];
    let close = value.end + (after.len() - after.trim_start_matches(blank).len());
    if before.ends_with("#{") && source[close..].starts_with('}') {
        Span::new(before.len() - 2, close + 1)
    } else {
        value
    }
}

/// The bit `piece` is: its decoded text, or a `#{…}` as `source` writes it. `None` for a
/// piece that is neither, which no `$` line spells.
fn bit<'a>(source: &'a str, piece: &Piece<'a>) -> Option<Bit<'a>> {
    match *piece {
        Piece::Text(text) => Some(Bit::Text(text)),
        Piece::Interp(value) => {
            let at = interp_span(source, value.span);
            Some(Bit::Interp(&source[at.start..at.end]))
        }
        Piece::Name(..) | Piece::Local(..) | Piece::Other => None,
    }
}

/// `bits` as one character or one `#{…}` each, so each step sees the next across them.
fn atoms<'s>(bits: &[Bit<'s>]) -> Vec<Atom<'s>> {
    let mut atoms = Vec::new();
    for bit in bits {
        match *bit {
            Bit::Text(text) => atoms.extend(text.chars().map(Atom::Char)),
            Bit::Interp(text) => atoms.push(Atom::Interp(text)),
        }
    }
    atoms
}

/// Whether the `#{…}` at `atoms[i]` stands where a hint can write it: written as one, and not
/// right after a `\`, which would escape the quote a `$` line puts around its value, a `$`,
/// which would read it as the shell's, or a `#`, which would read back as `##{`.
fn placed(atoms: &[Atom<'_>], i: usize) -> bool {
    let Atom::Interp(text) = atoms[i] else {
        return false;
    };
    let prev = i.checked_sub(1).map(|j| atoms[j]);
    text.starts_with("#{")
        && text.ends_with('}')
        && !matches!(prev, Some(Atom::Char('\\' | '$' | '#')))
}

/// Whether text character `c`, followed by `next`, opens a nested shell context a hint does
/// not place: a backtick, `$(` or `${`.
fn nests(c: char, next: Option<&Atom<'_>>) -> bool {
    c == '`' || (c == '$' && matches!(next, Some(Atom::Char('(' | '{'))))
}

/// The `$` command that runs what `bits`, an `sh` call's string, runs, with each `#{…}` one
/// argument: each `#{…}` written inside shell quotes is lifted out of them, the quote closed
/// before it and opened again before the text after it, and a pair left empty dropped. `None`
/// when no `$` line spells it so: a control character, a backtick, `$(` or `${` outside
/// single quotes, a `#{…}` right after a `\`, `$` or `#`, a quote left open, text a `$`
/// line does not read back as itself, or a `#{…}` the line could not quote.
fn dollar_command(bits: &[Bit<'_>]) -> Option<String> {
    let atoms = atoms(bits);
    let mut out = String::new();
    // Track the quote the text is in, whether `out` has it open, and whether the last thing
    // written opened it.
    let mut quote: Option<char> = None;
    let mut open = false;
    let mut opened = false;
    // Track a `\` outside single quotes, which escapes the next character.
    let mut escaped = false;
    for (i, atom) in atoms.iter().enumerate() {
        let next = atoms.get(i + 1);
        let c = match *atom {
            Atom::Interp(text) => {
                if escaped || !placed(&atoms, i) {
                    return None;
                }
                if let Some(q) = quote.filter(|_| open) {
                    if opened {
                        out.pop();
                    } else {
                        out.push(q);
                    }
                    open = false;
                }
                out.push_str(text);
                opened = false;
                continue;
            }
            Atom::Char(c) if c.is_control() => return None,
            Atom::Char(c) => c,
        };
        match quote {
            Some(q) if c == q && !escaped => {
                if open {
                    out.push(c);
                }
                quote = None;
                opened = false;
                continue;
            }
            Some(q) => {
                if !open {
                    out.push(q);
                    open = true;
                }
                if q == '"' && !escaped {
                    if nests(c, next) {
                        return None;
                    }
                    escaped = c == '\\';
                } else {
                    escaped = false;
                }
            }
            None if escaped => escaped = false,
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    out.push(c);
                    open = true;
                    opened = true;
                    continue;
                }
                _ if nests(c, next) => return None,
                _ => escaped = c == '\\',
            },
        }
        // Write a `#` that opens a `#{` in the text as `##{`, which a `$` line reads as it.
        if c == '#' && next == Some(&Atom::Char('{')) {
            out.push('#');
        }
        out.push(c);
        opened = false;
    }
    if quote.is_some() || escaped {
        return None;
    }
    let command = out.trim();
    (reads_back_as_a_dollar_line(command) && loads_as_a_dollar_line(command))
        .then(|| command.to_owned())
}

/// Whether the `$` line `$ {command}` can quote each of its `#{…}` (§7.11), as the reading
/// that loads it tells, so a hint never writes one that does not load.
fn loads_as_a_dollar_line(command: &str) -> bool {
    lex(&format!("$ {command}"))
        .tokens
        .iter()
        .any(|token| match &token.kind {
            TokenKind::Shell(segments) => dollar::places(segments.iter().map(dollar::Piece::from))
                .iter()
                .all(Result::is_ok),
            _ => false,
        })
}

/// The items of the `exec` list that runs what `bits`, an `sh` call's string, runs: its
/// words split at blanks outside shell quotes, the quotes and escapes taken off as the shell
/// takes them, joined by `, `. A word that is exactly one `#{e}` is `e` when `is_str` holds
/// for it, else `"#{e}"`, and any other word is a string. `None` when the shell would read
/// more than words: a character outside quotes that is not a letter, a digit, one of
/// [`PLAIN`] or escaped, a `$` or a backtick inside `"…"`, a `=` in the first word, a control
/// character, a quote left open, or a `#{…}` right after a `\`, `$` or `#`.
fn exec_items(bits: &[Bit<'_>], is_str: impl Fn(&str) -> bool) -> Option<String> {
    let atoms = atoms(bits);
    let mut words: Vec<Vec<Part<'_>>> = Vec::new();
    let mut word: Option<Vec<Part<'_>>> = None;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (i, atom) in atoms.iter().enumerate() {
        let c = match *atom {
            Atom::Interp(text) => {
                if escaped || !placed(&atoms, i) {
                    return None;
                }
                word.get_or_insert_with(Vec::new).push(Part::Interp(text));
                continue;
            }
            Atom::Char(c) if c.is_control() => return None,
            Atom::Char(c) => c,
        };
        let kept: &[char] = match quote {
            None if escaped => {
                escaped = false;
                &[c]
            }
            None => match c {
                ' ' => {
                    words.extend(word.take());
                    continue;
                }
                '\\' => {
                    escaped = true;
                    &[]
                }
                '\'' | '"' => {
                    quote = Some(c);
                    &[]
                }
                _ if !c.is_ascii() || c.is_ascii_alphanumeric() || PLAIN.contains(c) => &[c],
                _ => return None,
            },
            Some('\'') if c == '\'' => {
                quote = None;
                &[]
            }
            Some('\'') => &[c],
            Some(_) if escaped => {
                escaped = false;
                // Inside `"…"`, a `\` escapes only these, and stays before any other.
                if matches!(c, '$' | '`' | '"' | '\\') {
                    &[c]
                } else {
                    &['\\', c]
                }
            }
            Some(_) => match c {
                '"' => {
                    quote = None;
                    &[]
                }
                '\\' => {
                    escaped = true;
                    &[]
                }
                '$' | '`' => return None,
                _ => &[c],
            },
        };
        let word = word.get_or_insert_with(Vec::new);
        for &c in kept {
            match word.last_mut() {
                Some(Part::Text(text)) => text.push(c),
                _ => word.push(Part::Text(c.to_string())),
            }
        }
    }
    if quote.is_some() || escaped {
        return None;
    }
    words.extend(word);
    let first = words.first()?;
    if first
        .iter()
        .any(|part| matches!(part, Part::Text(text) if text.contains('=')))
    {
        return None;
    }
    let items: Vec<String> = words.iter().map(|word| exec_item(word, &is_str)).collect();
    Some(items.join(", "))
}

/// `word` as an `exec` item: the name a lone `#{name}` reads when `is_str` holds for it, else
/// an afk string.
fn exec_item(word: &[Part<'_>], is_str: impl Fn(&str) -> bool) -> String {
    if let [Part::Interp(text)] = word {
        let inner = text["#{".len()..text.len() - 1].trim_matches([' ', '\t']);
        if is_str(inner) {
            return inner.to_owned();
        }
    }
    let mut item = String::from("\"");
    for part in word {
        match part {
            Part::Text(text) => {
                for (i, c) in text.char_indices() {
                    match c {
                        '\\' | '"' => item.push('\\'),
                        '#' if text[i + 1..].starts_with('{') => item.push('#'),
                        _ => {}
                    }
                    item.push(c);
                }
            }
            Part::Interp(text) => item.push_str(text),
        }
    }
    item.push('"');
    item
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{Item, StrLit};
    use crate::parser::parse;

    #[test]
    fn a_safe_text_is_ascii_letters_digits_and_a_few_marks() {
        for text in ["build/x86_64:v1.2", "release", "a-b_c", "8080", "/", "."] {
            assert!(is_safe_text(text), "{text:?} is safe");
        }
        for text in [
            "", " ", "a b", "a;b", "$HOME", "a\"b", "a'b", "日本", "é", "a\n",
        ] {
            assert!(!is_safe_text(text), "{text:?} is not safe");
        }
    }

    /// The bits of `text`, where each `#{…}` is an interpolation as written.
    fn of(text: &str) -> Vec<Bit<'_>> {
        let mut bits = Vec::new();
        let mut rest = text;
        while let Some(start) = rest.find("#{") {
            let end = start + rest[start..].find('}').expect("a closed #{…}") + 1;
            if start > 0 {
                bits.push(Bit::Text(&rest[..start]));
            }
            bits.push(Bit::Interp(&rest[start..end]));
            rest = &rest[end..];
        }
        if !rest.is_empty() {
            bits.push(Bit::Text(rest));
        }
        bits
    }

    /// The statements of proc `p`, whose body is `body`, which must parse clean.
    fn parsed(body: &str) -> (String, Vec<Stmt>) {
        let (src, block) = parsed_block(body);
        (src, block.stmts)
    }

    /// The body of proc `p`, which is `body`, which must parse clean.
    fn parsed_block(body: &str) -> (String, Block) {
        let src = format!("p :: proc() {{\n  {body}\n}}\n");
        let parsed = parse(&src, crate::agent::fixture());
        assert!(
            parsed.diagnostics.is_empty(),
            "{body:?} parses clean: {:?}",
            parsed.diagnostics
        );
        let Some(Item::Decl(decl)) = parsed.file.items.into_iter().next() else {
            panic!("{body:?} declares p");
        };
        let DeclValue::Proc(proc) = decl.value else {
            panic!("p is a proc");
        };
        (src, proc.body)
    }

    /// `lit`'s text as the language reads it, each `#{…}` written `«#{…}»`.
    fn shown(src: &str, lit: &StrLit) -> String {
        lit.parts
            .iter()
            .map(|part| match part {
                StrPart::Text(text) => text.clone(),
                StrPart::Interp(value) => {
                    let at = interp_span(src, value.span);
                    format!("«{}»", &src[at.start..at.end])
                }
            })
            .collect()
    }

    /// What `$ {command}` reads back as.
    fn read_back(command: &str) -> String {
        let (src, stmts) = parsed(&format!("$ {command}"));
        let [Stmt {
            kind: StmtKind::Shell(line),
            ..
        }] = stmts.as_slice()
        else {
            panic!("$ {command} is one $ line");
        };
        shown(&src, &line.command)
    }

    /// The items `exec([ {items} ])` reads back as: a name as itself, a string as
    /// [`shown`] writes it, in quotes.
    fn items_read_back(items: &str) -> Vec<String> {
        let (src, stmts) = parsed(&format!("_ = exec([ {items} ])"));
        let [Stmt {
            kind: StmtKind::Assign { value, .. },
            ..
        }] = stmts.as_slice()
        else {
            panic!("one assignment");
        };
        let ExprKind::Call { args, .. } = &value.kind else {
            panic!("a call");
        };
        let ExprKind::List(items) = &args[0].value.kind else {
            panic!("a list");
        };
        items
            .iter()
            .map(|item| match &item.kind {
                ExprKind::Name(name) => name.clone(),
                ExprKind::Str(lit) => format!("\"{}\"", shown(&src, lit)),
                other => panic!("an item {other:?}"),
            })
            .collect()
    }

    /// Asserts that `sh` text `text` gives the `$` command `command`, which reads back as
    /// `shell`, each `#{…}` written `«#{…}»`.
    fn lifts(text: &str, command: &str, shell: &str) {
        assert_eq!(
            dollar_command(&of(text)).as_deref(),
            Some(command),
            "the $ command of {text:?}"
        );
        assert_eq!(read_back(command), shell, "what $ {command} reads back as");
    }

    #[test]
    fn a_dollar_command_lifts_each_interpolation_out_of_its_quotes() {
        lifts(
            "git checkout #{branch}",
            "git checkout #{branch}",
            "git checkout «#{branch}»",
        );
        lifts("echo '日本 #{x}'", "echo '日本 '#{x}", "echo '日本 '«#{x}»");
        lifts("test -n '#{x}'", "test -n #{x}", "test -n «#{x}»");
        lifts("echo '#{x} ✓'", "echo #{x}' ✓'", "echo «#{x}»' ✓'");
        lifts(
            "printf '[%s]\\n' \"hej #{name} då\"",
            "printf '[%s]\\n' \"hej \"#{name}\" då\"",
            "printf '[%s]\\n' \"hej \"«#{name}»\" då\"",
        );
        lifts("echo \"#{a}#{b}\"", "echo #{a}#{b}", "echo «#{a}»«#{b}»");
        lifts(
            "git push --branch=#{b} Zoë",
            "git push --branch=#{b} Zoë",
            "git push --branch=«#{b}» Zoë",
        );
        lifts(
            "notify \"say \\\"#{msg}\\\" \\\\ ok\"",
            "notify \"say \\\"\"#{msg}\"\\\" \\\\ ok\"",
            "notify \"say \\\"\"«#{msg}»\"\\\" \\\\ ok\"",
        );
        lifts(
            "  echo #{ run.id }  ",
            "echo #{ run.id }",
            "echo «#{ run.id }»",
        );
    }

    #[test]
    fn a_dollar_command_writes_a_text_interpolation_doubled() {
        let bits = [Bit::Text("echo a#{literal} "), Bit::Interp("#{x}")];
        assert_eq!(
            dollar_command(&bits).as_deref(),
            Some("echo a##{literal} #{x}"),
            "a text #{{ is written ##{{"
        );
        assert_eq!(
            read_back("echo a##{literal} #{x}"),
            "echo a#{literal} «#{x}»"
        );
        // A text `#{` that starts a word starts a shell comment, which holds the `#{…}`.
        let bits = [Bit::Text("echo #{literal} "), Bit::Interp("#{x}")];
        assert_eq!(dollar_command(&bits), None, "a #{{…}} in a comment");
        let long = format!("make {} #{{t}}", "日本".repeat(300));
        let command = dollar_command(&of(&long)).expect("a long command lifts");
        assert_eq!(command, long, "a long command is written whole");
    }

    #[test]
    fn a_dollar_command_refuses_what_no_dollar_line_spells() {
        for text in [
            "echo `id` #{x}",
            "echo $(date) #{x}",
            "echo ${HOME} #{x}",
            "echo \"$(date) #{x}\"",
            "echo \\#{x}",
            "echo $#{x}",
            "echo ##{x}",
            "echo '#{x}",
            "echo \"#{x}",
            "echo #{x} \\",
            "",
            "   ",
            "echo\t#{x}",
            "echo #{x}\nmake",
            "echo #{x}\r",
            "echo $[ #{x} ]",
            "make # for #{dir}",
            "echo $'it\\'s' ' #{x}",
        ] {
            assert_eq!(dollar_command(&of(text)), None, "{text:?} has no $ command");
        }
        // Hold the texts fmt keeps as calls, a `#{…}` beside them: a blank at either end is the
        // shell's to drop, and a `$` line cannot hold a tab or end in a `\`.
        for (text, command) in [
            ("make\tall #{x}", None),
            (" make #{x}", Some("make #{x}")),
            ("make #{x} ", Some("make #{x}")),
            ("make #{x} \\", None),
        ] {
            assert_eq!(dollar_command(&of(text)).as_deref(), command, "{text:?}");
        }
        assert_eq!(
            dollar_command(&[Bit::Interp("x")]),
            None,
            "an interpolation not written as #{{…}} has no $ command"
        );
    }

    /// Asserts that `sh` text `text` gives the `exec` items `items`, which read back as
    /// `shown`.
    fn splits(text: &str, items: &str, shown: &[&str]) {
        let is_str = |name: &str| matches!(name, "pkg" | "branch");
        assert_eq!(
            exec_items(&of(text), is_str).as_deref(),
            Some(items),
            "the items of {text:?}"
        );
        assert_eq!(
            items_read_back(items),
            shown,
            "what exec([ {items} ]) reads"
        );
    }

    #[test]
    fn exec_items_are_the_words_the_shell_reads() {
        splits(
            "cargo test -p #{pkg}",
            "\"cargo\", \"test\", \"-p\", pkg",
            &["\"cargo\"", "\"test\"", "\"-p\"", "pkg"],
        );
        splits(
            "make -j #{jobs}",
            "\"make\", \"-j\", \"#{jobs}\"",
            &["\"make\"", "\"-j\"", "\"«#{jobs}»\""],
        );
        splits(
            "git commit -m 'fix: 日本 ✓' --author=\"Zoë #{who}\"",
            "\"git\", \"commit\", \"-m\", \"fix: 日本 ✓\", \"--author=Zoë #{who}\"",
            &[
                "\"git\"",
                "\"commit\"",
                "\"-m\"",
                "\"fix: 日本 ✓\"",
                "\"--author=Zoë «#{who}»\"",
            ],
        );
        splits(
            "echo '' a\\ b \"q\\\"x\\y\" '#{branch}' #{literal}x",
            "\"echo\", \"\", \"a b\", \"q\\\"x\\\\y\", branch, \"#{literal}x\"",
            &[
                "\"echo\"",
                "\"\"",
                "\"a b\"",
                "\"q\"x\\y\"",
                "branch",
                "\"«#{literal}»x\"",
            ],
        );
        let bits = [Bit::Text("printf 'a #{b}' ")];
        assert_eq!(
            exec_items(&bits, |_| false).as_deref(),
            Some("\"printf\", \"a ##{b}\""),
            "a text #{{ is written ##{{ in its item"
        );
        assert_eq!(
            items_read_back("\"printf\", \"a ##{b}\""),
            ["\"printf\"", "\"a #{b}\""]
        );
    }

    #[test]
    fn exec_items_refuse_what_the_shell_reads_as_more_than_words() {
        for text in [
            "make | tee log #{x}",
            "make; rm #{x}",
            "make && rm #{x}",
            "make > log #{x}",
            "rm *.o #{x}",
            "FOO=1 make #{x}",
            "echo \"$HOME\" #{x}",
            "echo \"`id`\" #{x}",
            "echo 'open #{x}",
            "echo \\#{x}",
            "echo #{x}\tmake",
            "echo ~ #{x}",
            "echo #comment #{x}",
            "",
        ] {
            assert_eq!(
                exec_items(&of(text), |_| true),
                None,
                "{text:?} has no items"
            );
        }
    }

    #[test]
    fn a_string_literal_is_split_into_text_and_locals() {
        let (src, block) = parsed_block("line := \"#{base} status — 日本 #{dir}\"");
        let [Stmt {
            kind: StmtKind::Let { value, .. },
            ..
        }] = block.stmts.as_slice()
        else {
            panic!("one :=");
        };
        let got = pieces(value, |name| name == "base");
        let [Piece::Local("base", local), Piece::Text(" status — 日本 "), Piece::Interp(interp)] =
            got.as_slice()
        else {
            panic!("a local, text and an interpolation: {got:?}");
        };
        assert_eq!(bit(&src, &got[2]), Some(Bit::Interp("#{dir}")));
        assert_eq!(bit(&src, &got[1]), Some(Bit::Text(" status — 日本 ")));
        assert_eq!(bit(&src, &got[0]), None, "a local is no bit");
        assert_eq!(&src[interp_span(&src, local.span).start..][..7], "#{base}");
        assert_eq!(&src[interp_span(&src, interp.span).start..][..6], "#{dir}");
        // A `+` builds no string, so it is no piece of one.
        let (_, block) = parsed_block("x := a + b");
        let [Stmt {
            kind: StmtKind::Let { value, .. },
            ..
        }] = block.stmts.as_slice()
        else {
            panic!("one :=");
        };
        assert!(matches!(pieces(value, |_| true).as_slice(), [Piece::Other]));
    }

    #[test]
    fn the_commands_are_the_names_given_nothing_but_string_literals() {
        let (_, block) = parsed_block(
            "c := \"cargo test\"\n  c = \"#{c} --workspace\"\n  b := branch\n  d := \"x\"\n  d = b",
        );
        let index = BodyIndex::new(&block);
        let mut commands: Vec<&str> = index.commands.iter().copied().collect();
        commands.sort_unstable();
        assert_eq!(commands, ["c"]);
    }

    #[test]
    fn interp_span_takes_the_braces_and_the_blanks_inside_them() {
        let src = "x := \"a #{  name } b #{ f(\"}\") }\"";
        let at = |needle: &str| {
            let start = src.find(needle).expect("the needle");
            Span::new(start, start + needle.len())
        };
        let name = interp_span(src, at("name"));
        assert_eq!(&src[name.start..name.end], "#{  name }");
        let call = interp_span(src, at("f(\"}\")"));
        assert_eq!(&src[call.start..call.end], "#{ f(\"}\") }");
        assert_eq!(
            interp_span(src, at("a")),
            at("a"),
            "no #{{ before it, no braces"
        );
    }

    #[test]
    fn found_keeps_the_two_earliest_whatever_the_order() {
        let at = |start| Span::new(start, start + 4);
        let mut forward = Found::default();
        let mut backward = Found::default();
        for start in [10, 30, 20, 30, 40] {
            forward.add(at(start), "#{a}");
        }
        for start in [40, 30, 20, 10, 10] {
            backward.add(at(start), "#{a}");
        }
        for found in [forward, backward] {
            assert_eq!(found.first.map(|f| f.0), Some(at(10)), "the earliest first");
            assert_eq!(found.second.map(|s| s.0), Some(at(20)), "the next second");
        }
    }

    #[test]
    fn a_hint_body_is_cut_at_its_limit() {
        let wide = "日".repeat(HINT_CHARS + 5);
        let cut = cut_to(&wide, HINT_CHARS);
        assert_eq!(cut.chars().count(), HINT_CHARS + 1, "200 characters and …");
        assert!(cut.ends_with('…'), "a cut body ends in …");
        let fits = "x".repeat(HINT_CHARS);
        assert_eq!(
            cut_to(&fits, HINT_CHARS),
            fits,
            "a body that fits stays whole"
        );
    }
}

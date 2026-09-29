//! The checker's half of the settings checks (lang-v2 §9-§13, §16.3, §16.4, §17.1,
//! §18.2, §18.3): which schema each body is checked against, and the rules that need
//! the rest of the program.
//!
//! [`schema::check_body`] runs every body-local rule through [`CheckerCx`], which types
//! values with the checker, evaluates them with [`Checker::load_value`] and walks code
//! slots as code. What is left here needs more than one body: a plugin's kinds, looked
//! up through the file's imports (§16.3); a service's lane and sandbox; which service
//! reaches which proc and agent, for where `run.*` may appear (§14.7, §9.4); the names
//! instance copies reserve (§12.5); and the companions' config files (§16.4).
//!
//! Decisions the spec leaves to the checker:
//! - **Load-time values** for value checks are literals, negated literals, interpolated
//!   strings, constants, `pkg.NAME`, `env.NAME` and `run.<field>` (deferred). Anything
//!   else is unknown, and its value checks are skipped.
//! - **`run.*` in code is judged by reachability.** A proc's `run.claim` is an error when
//!   a slot of a service whose trigger claims nothing calls it, directly or through other
//!   procs, and `run.duration`, `run.cost` and `run.turns` when a slot other than a
//!   post-run hook does; a proc no slot reaches is not judged. One error per use, noting
//!   the first offending service. A constant holding `run.*` contributes its fields at
//!   each use.
//! - **An agent used by a service** is one named anywhere in code the service's slots
//!   reach; a templated agent group counts every expansion. `run.claim` in its settings
//!   under a service whose trigger claims nothing is an error at the setting.
//! - **Plugin kinds** (§16.3): `K(leaf)` is the plugin's main kind of the role, and
//!   `K(leaf.kind)` any other. A provider whose manifest has no schema (a proto 1 one)
//!   is an error at each import of it, and has no kinds.
//! - **An invalid agent `timeout`** is one that is not a duration, or is not above `0s`.
//! - **Monthly warnings follow v1**: days 29 to 31, and `fifth_<mon…sun>`, but not
//!   `fifth_weekday` or any `last` token (ADR-0078).
//! - **A weak webhook `secret`** is a known one shorter than
//!   [`MIN_SECRET_LEN`](schema::MIN_SECRET_LEN) characters (ADR-0055).
//! - **`instances auto`** warns under a trigger that claims nothing, and on a lane of one
//!   slot; a paused lane has its own warning only.
//! - **A sandboxed `work_dir`** is judged only when it and every bind are known: a bind
//!   holding `run.*` never covers it, and a path covers itself and what is under it.
//! - **An unresolved skill** is a known name no bundled or installed plugin skill has;
//!   `afkd doctor` still looks in the project's and the config directory's skills.

use std::collections::{HashMap, HashSet};

use super::{key, Checker, Code, DeclKey, Owner, Scope, Site, Slot, VALUE};
use crate::ast::{
    self, Block, Body, DefKind, Definition, Expr, ExprKind, Member, QName, Setting, SettingValue,
    StrPart, UnaryOp,
};
use crate::consts::{Deferred, Piece, Value};
use crate::diag::{Diagnostic, Span};
use crate::ir;
use crate::package::{FileDiagnostic, FileId, PluginShape};
use crate::resolve::{flatten, member_key, member_span, Resolved, Target, TopName};
use crate::schema::{
    self, check_body, check_file, BodySite, Key, KindSchema, RunRead, Schema, Schemas, SettingsCx,
    Timing, ValueType, AGENT_KINDS, MAX_DESCRIPTION_LEN, MAX_ICON_WIDTH, MIN_SECRET_LEN,
    TRIGGER_KINDS,
};
use crate::suggest::nearest;
use crate::types::{kind_text, Type};

/// The body of a definition written without one: `name :: queue`.
static EMPTY: Body = Body {
    settings: Vec::new(),
    span: Span { start: 0, end: 0 },
};

/// The service a body belongs to, for its code slots.
#[derive(Clone, Copy)]
struct Service<'a> {
    decl: &'a ast::Decl,
    /// The running service (§14.3): the service itself, unless it is templated.
    running: Option<&'a ast::Decl>,
    /// Its trigger kind as written.
    kind: &'a QName,
    claims: bool,
}

/// [`SettingsCx`] for a definition's or the `daemon` block's body.
struct CheckerCx<'c, 'a> {
    checker: &'c mut Checker<'a>,
    sc: &'c mut Scope<'a>,
    service: Option<Service<'a>>,
}

impl<'a> SettingsCx<'a> for CheckerCx<'_, 'a> {
    fn ty(&mut self, expr: &'a Expr, expected: Option<&Type>) -> Type {
        self.checker
            .in_code(self.sc, Site::Setting, Code::None, |this, sc| {
                this.expr(sc, expr, expected, VALUE)
            })
    }

    fn value(&mut self, expr: &'a Expr) -> Option<Value> {
        self.checker.load_value(self.sc, expr)
    }

    fn run_reads(&mut self, expr: &'a Expr) -> Vec<RunRead> {
        let mut out = Vec::new();
        self.checker.run_reads(self.sc, expr, &mut out);
        out
    }

    fn resolves(&self, name: &str) -> bool {
        self.sc.local(name).is_some() || self.checker.lookup(self.sc.file, name).is_some()
    }

    fn near(&self, name: &str, ty: &ValueType) -> Option<String> {
        let kind = match ty {
            ValueType::Sandbox => DefKind::Sandbox,
            ValueType::Queue => DefKind::Queue,
            _ => return None,
        };
        let checker = &*self.checker;
        let pkg = checker.file_pkg(self.sc.file)?;
        let defs: Vec<(&str, FileId, Span)> = checker.resolved.packages[pkg]
            .names
            .iter()
            .filter_map(|(n, top)| match top {
                TopName::Decl(d) => match &d.decl.value {
                    ast::DeclValue::Def(def) if def.kind == kind => {
                        Some((n.as_str(), d.file, d.decl.name.ident.span))
                    }
                    _ => None,
                },
                TopName::Group(_) => None,
            })
            .collect();
        let spellings: Vec<&str> = defs.iter().map(|(n, ..)| *n).collect();
        let near = nearest(name, &spellings)?;
        let (_, file, span) = defs.iter().find(|(n, ..)| *n == near)?;
        Some(format!(
            "did you mean \"{near}\" {}?",
            checker.at(*file, *span)
        ))
    }

    fn code(&mut self, key: &Key, timing: Timing, block: &'a Block) {
        let slot = self.service.map(|service| {
            self.checker.slots.push(Slot {
                service: service.decl,
                file: self.sc.file,
                key: key.name.clone(),
                timing,
                kind: kind_text(service.kind),
                claims: service.claims,
            });
            self.checker.slots.len() - 1
        });
        let running = self.service.and_then(|s| s.running);
        let code = Code::Slot {
            service: running,
            slot,
        };
        self.checker
            .in_code(self.sc, Site::Code, code, |this, sc| this.block(sc, block));
    }

    fn untyped(&mut self, value: &'a SettingValue) {
        let running = self.service.and_then(|s| s.running);
        self.checker.untyped(self.sc, value, running);
    }

    fn at(&self, span: Span) -> String {
        self.checker.at(self.sc.file, span)
    }

    fn text(&self, span: Span) -> String {
        self.checker.text(self.sc.file, span).to_string()
    }

    fn push(&mut self, diagnostic: Diagnostic) {
        self.checker.push(self.sc.file, diagnostic);
    }
}

/// `setting`'s value, when it is an expression.
fn expr_of<'a>(set: &HashMap<&'a str, &'a Setting>, key: &str) -> Option<&'a Expr> {
    match &set.get(key)?.value {
        SettingValue::Expr(expr) => Some(expr),
        _ => None,
    }
}

/// Whether `expr` is bare word `word`.
fn is_word(expr: &Expr, word: &str) -> bool {
    matches!(&expr.kind, ExprKind::Name(name) if name == word)
}

impl<'a> Checker<'a> {
    // --- Bodies -----------------------------------------------------------------------

    /// Checks `body` against `schema` through [`CheckerCx`].
    fn body(
        &mut self,
        sc: &mut Scope<'a>,
        body: &'a Body,
        schema: &Schema,
        site: &BodySite<'_>,
        service: Option<Service<'a>>,
    ) -> HashMap<&'a str, &'a Setting> {
        let mut cx = CheckerCx {
            checker: self,
            sc,
            service,
        };
        check_body(&mut cx, body, schema, site)
    }

    /// Types every setting of `body` for its own consistency only: its schema is not
    /// known, which is already reported.
    fn untyped_body(&mut self, sc: &mut Scope<'a>, body: &'a Body, service: Option<&'a ast::Decl>) {
        for setting in &body.settings {
            self.untyped(sc, &setting.value, service);
        }
    }

    /// A definition's body against its schema, then the rules of its kind.
    pub(super) fn def_settings(
        &mut self,
        sc: &mut Scope<'a>,
        decl: &'a ast::Decl,
        def: &'a Definition,
    ) {
        let body = def.body.as_ref().unwrap_or(&EMPTY);
        match def.kind {
            DefKind::Queue => self.queue(sc, decl, body),
            DefKind::Sandbox => self.sandbox(sc, decl, body),
            DefKind::Agent => self.agent(sc, decl, def, body),
            DefKind::Service => self.service(sc, decl, def, body),
        }
    }

    fn queue(&mut self, sc: &mut Scope<'a>, decl: &'a ast::Decl, body: &'a Body) {
        let site = BodySite {
            what: "queue".into(),
            span: decl.name.ident.span,
            other: None,
        };
        let set = self.body(sc, body, &schema::queue(), &site, None);
        let Some(slots) = expr_of(&set, "slots") else {
            return;
        };
        if self.load_value(sc, slots) == Some(Value::Int(0)) {
            let name = &decl.name.ident.name;
            self.push(
                sc.file,
                Diagnostic::warning(slots.span, format!("queue \"{name}\" is paused at slots 0"))
                    .note("every run on it waits until the lane gets a slot")
                    .hint("give it a slot, or open it at run time with queue.set_slots"),
            );
        }
    }

    fn sandbox(&mut self, sc: &mut Scope<'a>, decl: &'a ast::Decl, body: &'a Body) {
        let name = &decl.name.ident;
        let site = BodySite {
            what: "sandbox".into(),
            span: name.span,
            other: None,
        };
        let set = self.body(sc, body, &schema::sandbox(), &site, None);
        let binds = ["read_only", "read_write"].map(|k| set.contains_key(k));
        if !set.contains_key("network") && binds == [false, false] {
            self.push(
                sc.file,
                Diagnostic::error(
                    name.span,
                    format!(
                        "sandbox \"{}\" sets none of network, read_only and read_write",
                        name.name
                    ),
                )
                .hint("set at least one of them"),
            );
            return;
        }
        if binds == [false, false] {
            return;
        }
        let reaches = match expr_of(&set, "read_write") {
            None => false,
            Some(rw) => {
                let mut reads = Vec::new();
                self.run_reads(sc, rw, &mut reads);
                // A bind not known at load may hold it.
                reads.iter().any(|r| r.field == "scratch_dir") || self.load_value(sc, rw).is_none()
            }
        };
        if !reaches {
            self.push(
                sc.file,
                Diagnostic::warning(
                    name.span,
                    format!(
                        "sandbox \"{}\" does not bind the run scratch dir",
                        name.name
                    ),
                )
                .note("a step that writes to $AFKD_SCRATCH_DIR inside it fails")
                .hint("add run.scratch_dir to read_write"),
            );
        }
    }

    fn agent(
        &mut self,
        sc: &mut Scope<'a>,
        decl: &'a ast::Decl,
        def: &'a Definition,
        body: &'a Body,
    ) {
        let Some(kind) = &def.arg else {
            return self.untyped_body(sc, body, None);
        };
        let Some(found) = self.kind_schema(sc.file, DefKind::Agent, kind) else {
            return self.untyped_body(sc, body, None);
        };
        let written = kind_text(kind);
        // A compiled-in kind notes a key the other compiled-in kind has.
        let other = match written.as_str() {
            "claude" => Some("codex"),
            "codex" => Some("claude"),
            _ => None,
        }
        .and_then(|k| Some((k, schema::agent(k)?)));
        let site = BodySite {
            what: format!("agent({written})"),
            span: decl.name.ident.span,
            other: other.as_ref().map(|(k, s)| (*k, s)),
        };
        let set = self.body(sc, body, &found.settings, &site, None);
        if let Some(timeout) = expr_of(&set, "timeout") {
            if let Some(Value::Duration(ms)) = self.load_value(sc, timeout) {
                if ms <= 0 {
                    self.push(
                        sc.file,
                        Diagnostic::error(timeout.span, "timeout must be longer than 0s"),
                    );
                }
            }
        }
        if let Some(skills) = expr_of(&set, "skills") {
            self.skills(sc, skills);
        }
        for setting in &body.settings {
            let allows_claim = found
                .settings
                .key(&setting.key.name)
                .is_some_and(|k| k.run.allows("claim"));
            let SettingValue::Expr(value) = &setting.value else {
                continue;
            };
            if !allows_claim {
                continue;
            }
            let mut reads = Vec::new();
            self.run_reads(sc, value, &mut reads);
            for read in reads.into_iter().filter(|r| r.field == "claim") {
                self.agent_claims
                    .entry(key(decl))
                    .or_default()
                    .push((sc.file, read));
            }
        }
    }

    /// §9.5, §18.3: a skill no bundled or installed plugin skill has.
    fn skills(&mut self, sc: &Scope<'a>, skills: &'a Expr) {
        let items: Vec<(Span, Option<Value>)> = match &skills.kind {
            ExprKind::List(items) => items
                .iter()
                .map(|item| (item.span, self.load_value(sc, item)))
                .collect(),
            _ => match self.load_value(sc, skills) {
                Some(Value::List(values)) => {
                    values.into_iter().map(|v| (skills.span, Some(v))).collect()
                }
                _ => Vec::new(),
            },
        };
        for (span, value) in items {
            let Some(Value::Str(name)) = value else {
                continue;
            };
            if self.opts.schemas.has_skill(&name) {
                continue;
            }
            self.push(
                sc.file,
                Diagnostic::warning(
                    span,
                    format!("skill \"{name}\" is not bundled or provided by an installed plugin"),
                )
                .note("afkd doctor also looks in <work_dir>/.afkd/skills/ and the config directory's skills/"),
            );
        }
    }

    fn service(
        &mut self,
        sc: &mut Scope<'a>,
        decl: &'a ast::Decl,
        def: &'a Definition,
        body: &'a Body,
    ) {
        let running = decl.name.index.is_none().then_some(decl);
        let Some(kind) = &def.arg else {
            return self.untyped_body(sc, body, running);
        };
        let Some(found) = self.kind_schema(sc.file, DefKind::Service, kind) else {
            return self.untyped_body(sc, body, running);
        };
        let written = kind_text(kind);
        let schema = schema::service_reserved().with(&found.settings);
        let site = BodySite {
            what: format!("service({written})"),
            span: decl.name.ident.span,
            other: None,
        };
        let service = Service {
            decl,
            running,
            kind,
            claims: found.claims,
        };
        let set = self.body(sc, body, &schema, &site, Some(service));

        if let (Some(priority), false) = (set.get("priority"), set.contains_key("queue")) {
            self.push(
                sc.file,
                Diagnostic::error(priority.key.span, "priority needs a queue")
                    .hint("add queue <lane>: priority orders the runs waiting on a lane"),
            );
        }
        if let Some(description) = expr_of(&set, "description") {
            if let Some(Value::Str(text)) = self.load_value(sc, description) {
                self.description(sc, description.span, &text);
            }
        }
        if let Some(icon) = expr_of(&set, "icon") {
            if let Some(Value::Str(text)) = self.load_value(sc, icon) {
                self.icon(sc, icon.span, &text);
            }
        }
        if let Some(instances) = expr_of(&set, "instances").filter(|e| is_word(e, "auto")) {
            self.auto_instances(
                sc,
                instances,
                &written,
                found.claims,
                expr_of(&set, "queue"),
            );
        }
        match written.as_str() {
            "webhook" => {
                if let Some(secret) = expr_of(&set, "secret") {
                    if let Some(Value::Str(text)) = self.load_value(sc, secret) {
                        if text.chars().count() < MIN_SECRET_LEN {
                            self.push(
                                sc.file,
                                Diagnostic::warning(
                                    secret.span,
                                    format!(
                                        "webhook secret is shorter than {MIN_SECRET_LEN} characters"
                                    ),
                                )
                                .note("the secret is the only credential the trigger has"),
                            );
                        }
                    }
                }
            }
            "monthly" => {
                if let Some(Expr {
                    kind: ExprKind::List(days),
                    ..
                }) = expr_of(&set, "day")
                {
                    for day in days {
                        self.monthly_day(sc, day);
                    }
                }
            }
            _ => {}
        }
        if let (Some(work_dir), Some(sandbox)) =
            (expr_of(&set, "work_dir"), expr_of(&set, "sandbox"))
        {
            self.work_dir_bound(sc, work_dir, sandbox);
        }
    }

    /// §12.1: 1 to 200 characters, none of them a control character.
    fn description(&mut self, sc: &Scope<'a>, span: Span, text: &str) {
        let n = text.chars().count();
        let message = if n == 0 {
            "description is empty".to_string()
        } else if n > MAX_DESCRIPTION_LEN {
            format!("description is {n} characters long, over the {MAX_DESCRIPTION_LEN} allowed")
        } else if let Some(c) = text.chars().find(|c| c.is_control()) {
            format!(
                "description holds the control character {}",
                c.escape_debug()
            )
        } else {
            return;
        };
        self.push(sc.file, Diagnostic::error(span, message));
    }

    /// §12.1: 1 to 8 display cells, none of them a control character.
    fn icon(&mut self, sc: &Scope<'a>, span: Span, text: &str) {
        use unicode_width::UnicodeWidthStr;
        let message = if text.is_empty() {
            "icon is empty".to_string()
        } else if let Some(c) = text.chars().find(|c| c.is_control()) {
            format!("icon holds the control character {}", c.escape_debug())
        } else if text.width() > MAX_ICON_WIDTH {
            format!(
                "icon is {} cells wide, over the {MAX_ICON_WIDTH} allowed",
                text.width()
            )
        } else {
            return;
        };
        self.push(sc.file, Diagnostic::error(span, message));
    }

    /// §12.5, §18.3: `instances auto` grows with claimed work, one copy per free slot.
    fn auto_instances(
        &mut self,
        sc: &Scope<'a>,
        instances: &'a Expr,
        kind: &str,
        claims: bool,
        queue: Option<&'a Expr>,
    ) {
        if !claims {
            self.push(
                sc.file,
                Diagnostic::warning(
                    instances.span,
                    format!("instances auto behind service({kind}) adds runs, not capacity"),
                )
                .note(format!(
                    "an auto pool grows with claimed work, and service({kind}) claims nothing"
                )),
            );
            return;
        }
        let Some(lane) = queue.and_then(|q| self.def_ref(sc, q)) else {
            return;
        };
        let (lane_file, lane_slots) = self.lane_slots(lane);
        if lane_slots == Some(1) {
            let note = format!(
                "queue \"{}\" {} admits one run at a time",
                lane.name.ident.name,
                self.at(lane_file, lane.name.ident.span)
            );
            self.push(
                sc.file,
                Diagnostic::warning(
                    instances.span,
                    "instances auto on a 1-slot lane never grows",
                )
                .note(note)
                .hint("give the lane more slots, or drop instances auto"),
            );
        }
    }

    /// Lane `lane`'s file and declared slots, when known.
    fn lane_slots(&self, lane: &'a ast::Decl) -> (FileId, Option<i64>) {
        let file = self.sites[&key(lane)].file;
        let ast::DeclValue::Def(def) = &lane.value else {
            return (file, None);
        };
        let slots = def
            .body
            .iter()
            .flat_map(|b| &b.settings)
            .find(|s| s.key.name == "slots");
        let Some(slots) = slots else {
            return (file, Some(1));
        };
        let SettingValue::Expr(value) = &slots.value else {
            return (file, None);
        };
        let sc = Scope::new(file, Site::Setting);
        match self.load_value(&sc, value) {
            Some(Value::Int(n)) => (file, Some(n)),
            _ => (file, None),
        }
    }

    /// §13.4, §18.3: a day some months skip.
    fn monthly_day(&mut self, sc: &Scope<'a>, day: &'a Expr) {
        const WEEKDAYS: [(&str, &str); 7] = [
            ("mon", "Mondays"),
            ("tue", "Tuesdays"),
            ("wed", "Wednesdays"),
            ("thu", "Thursdays"),
            ("fri", "Fridays"),
            ("sat", "Saturdays"),
            ("sun", "Sundays"),
        ];
        let message = match &day.kind {
            ExprKind::Name(word) => {
                let Some((_, days)) = word
                    .strip_prefix("fifth_")
                    .and_then(|d| WEEKDAYS.iter().find(|(w, _)| *w == d))
                else {
                    return;
                };
                format!("{word} never runs in a month with only four {days}")
            }
            _ => match self.load_value(sc, day) {
                Some(Value::Int(n @ 29..=31)) => {
                    format!("day {n} never runs in a month shorter than {n} days")
                }
                _ => return,
            },
        };
        self.push(
            sc.file,
            Diagnostic::warning(day.span, message)
                .note("such a month is skipped, not shifted to its last day")
                .hint("use last or a last_<weekday> token for the end of every month"),
        );
    }

    /// §10.1, §18.3: a sandboxed service's `work_dir` under none of its sandbox's binds.
    fn work_dir_bound(&mut self, sc: &Scope<'a>, work_dir: &'a Expr, sandbox: &'a Expr) {
        let Some(Value::Str(dir)) = self.load_value(sc, work_dir) else {
            return;
        };
        let Some(jail) = self.def_ref(sc, sandbox) else {
            return;
        };
        let ast::DeclValue::Def(def) = &jail.value else {
            return;
        };
        let jail_file = self.sites[&key(jail)].file;
        let jail_sc = Scope::new(jail_file, Site::Setting);
        let mut binds = Vec::new();
        for setting in def.body.iter().flat_map(|b| &b.settings) {
            if !matches!(setting.key.name.as_str(), "read_only" | "read_write") {
                continue;
            }
            let SettingValue::Expr(value) = &setting.value else {
                return;
            };
            match self.load_value(&jail_sc, value) {
                Some(Value::List(items)) => binds.extend(items),
                _ => return,
            }
        }
        let under = |bind: &str| {
            let (dir, bind) = (dir.trim_end_matches('/'), bind.trim_end_matches('/'));
            dir == bind || dir.starts_with(&format!("{bind}/"))
        };
        // A bind holding `run.*` is resolved per run, so it never covers.
        let covered = binds
            .iter()
            .any(|b| matches!(b, Value::Str(bind) if under(bind)));
        if covered {
            return;
        }
        let note = format!(
            "sandbox \"{}\" is declared here {}",
            jail.name.ident.name,
            self.at(jail_file, jail.name.ident.span)
        );
        self.push(
            sc.file,
            Diagnostic::warning(
                work_dir.span,
                format!("work_dir \"{dir}\" is not under a path the sandbox binds"),
            )
            .note(note)
            .hint("bind work_dir in read_write or read_only, or move it under a bound path"),
        );
    }

    /// The definition a setting's value names: `lane`, `pkg.lane`.
    fn def_ref(&self, sc: &Scope<'a>, expr: &Expr) -> Option<&'a ast::Decl> {
        match &expr.kind {
            ExprKind::Name(name) if sc.local(name).is_none() => match self.lookup(sc.file, name)? {
                Target::Decl { decl, .. } => Some(decl),
                _ => None,
            },
            ExprKind::Field {
                base,
                member: Member::Name(member),
            } => match &base.kind {
                ExprKind::Name(name) if sc.local(name).is_none() => {
                    let Target::Package(pkg) = self.lookup(sc.file, name)? else {
                        return None;
                    };
                    match self.resolved.packages.get(pkg)?.names.get(&member.name)? {
                        TopName::Decl(declared) => Some(declared.decl),
                        TopName::Group(_) => None,
                    }
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// The `daemon` block (§17.1).
    pub(super) fn daemon_settings(&mut self, sc: &mut Scope<'a>, daemon: &'a ast::Daemon) {
        let site = BodySite {
            what: "daemon".into(),
            span: Span::new(daemon.span.start, daemon.span.start + "daemon".len()),
            other: None,
        };
        let set = self.body(sc, &daemon.body, &schema::daemon(), &site, None);
        if let (Some(listen), false) = (set.get("listen"), set.contains_key("password")) {
            self.push(
                sc.file,
                Diagnostic::error(listen.key.span, "listen needs a password")
                    .hint("set password, or password none to bind unauthenticated"),
            );
        }
        if let Some(password) = expr_of(&set, "password").filter(|e| is_word(e, "none")) {
            self.push(
                sc.file,
                Diagnostic::warning(
                    password.span,
                    "password none binds the TCP endpoint unauthenticated",
                )
                .note("anyone who reaches the listen address controls afkd")
                .hint("a literal password \"none\" is quoted"),
            );
        }
    }

    // --- Kinds (§4.2, §9.2, §13, §16.3) -----------------------------------------------

    /// The schema of kind `kind` of an `agent(…)` or `service(…)` in `file`: a
    /// compiled-in kind, or a kind of a provider plugin the file imports. `None` when the
    /// kind is not one, which is reported here or already by the resolver.
    pub(super) fn kind_schema(
        &mut self,
        file: FileId,
        role: DefKind,
        kind: &QName,
    ) -> Option<KindSchema> {
        let fault = match find_kind(self.resolved, self.opts.schemas, file, role, kind) {
            Ok(found) => return Some(found.schema),
            Err(KindFault::Reported) => return None,
            Err(fault) => fault,
        };
        let first = kind.segments[0].name.as_str();
        let what = role.as_str();
        let written = kind_text(kind);
        let diag = match fault {
            KindFault::Reported => return None,
            KindFault::NoMain { install, kinds } => {
                let diag = Diagnostic::error(
                    kind.span,
                    format!("plugin {first} marks no main {what} kind"),
                );
                if kinds.is_empty() {
                    diag.note(format!("{install} provides no {what} kinds"))
                } else {
                    let named: Vec<String> = kinds
                        .iter()
                        .map(|k| format!("{what}({first}.{k})"))
                        .collect();
                    diag.hint(format!("name one of its kinds: {}", named.join(", ")))
                }
            }
            KindFault::Main => Diagnostic::error(
                kind.span,
                format!("{written} is the main kind of plugin {first}"),
            )
            .hint(format!("write {what}({first})")),
            KindFault::OtherRole => {
                let other_what = if role == DefKind::Agent {
                    "service"
                } else {
                    "agent"
                };
                Diagnostic::error(
                    kind.span,
                    format!(
                        "{written} is {} kind, not {} kind",
                        article(other_what),
                        article(what)
                    ),
                )
                .hint(format!(
                    "declare {} of it: {other_what}({written})",
                    article(other_what)
                ))
            }
            KindFault::Unknown { install, names } => {
                unknown_plugin_kind(kind.span, &written, &names, &install, what)
            }
        };
        self.push(file, diag);
        None
    }

    /// The agent kinds a written type names (§9.2), each checked.
    pub(super) fn type_kinds(&mut self, file: FileId, ty: &ast::Type) {
        match &ty.kind {
            ast::TypeKind::Agent(Some(kind)) => {
                self.kind_schema(file, DefKind::Agent, kind);
            }
            ast::TypeKind::List(item) | ast::TypeKind::Map(item) => self.type_kinds(file, item),
            _ => {}
        }
    }

    // --- Values -------------------------------------------------------------------------

    /// `expr`'s value, when known at load: literals, negated literals, interpolated
    /// strings, constants, `pkg.NAME`, `env.NAME`, and `run.<field>` (deferred).
    pub(super) fn load_value(&self, sc: &Scope<'a>, expr: &Expr) -> Option<Value> {
        let expr = super::strip_parens(expr);
        Some(match &expr.kind {
            ExprKind::Int(n) => Value::Int(*n),
            ExprKind::Duration { value, unit } => {
                Value::Duration(i64::try_from(value.checked_mul(unit.millis())?).ok()?)
            }
            ExprKind::Bool(b) => Value::Bool(*b),
            ExprKind::Str(lit) => {
                let mut pieces: Vec<Piece> = Vec::new();
                let mut deferred = false;
                for part in &lit.parts {
                    let text = match part {
                        StrPart::Text(text) => text.clone(),
                        StrPart::Interp(inner) => {
                            let value = self.load_value(sc, inner)?;
                            if value.is_deferred() {
                                deferred = true;
                                pieces.push(Piece::Value(value));
                                continue;
                            }
                            value.interp_text()?
                        }
                    };
                    match pieces.last_mut() {
                        Some(Piece::Text(last)) => last.push_str(&text),
                        _ => pieces.push(Piece::Text(text)),
                    }
                }
                if deferred {
                    Value::Deferred(Box::new(Deferred::Interp(pieces)))
                } else {
                    let text = pieces
                        .into_iter()
                        .map(|p| match p {
                            Piece::Text(text) => text,
                            Piece::Value(_) => String::new(),
                        })
                        .collect();
                    Value::Str(text)
                }
            }
            ExprKind::Unary {
                op: UnaryOp::Neg,
                operand,
            } => match self.load_value(sc, operand)? {
                Value::Int(n) => Value::Int(n.checked_neg()?),
                Value::Duration(ms) => Value::Duration(ms.checked_neg()?),
                _ => return None,
            },
            ExprKind::List(items) => Value::List(
                items
                    .iter()
                    .map(|item| self.load_value(sc, item))
                    .collect::<Option<_>>()?,
            ),
            ExprKind::Map(entries) => Value::Map(
                entries
                    .iter()
                    .map(|e| Some((e.key.name.clone(), self.load_value(sc, &e.value)?)))
                    .collect::<Option<_>>()?,
            ),
            ExprKind::Name(name) if sc.local(name).is_none() => match self.lookup(sc.file, name)? {
                Target::Decl { decl, .. } => self.const_value(decl)?.clone(),
                _ => return None,
            },
            ExprKind::Field { .. } => {
                let (root, members) = flatten(expr);
                let ExprKind::Name(name) = &root.kind else {
                    return None;
                };
                let ([(member, _)], None) = (members.as_slice(), sc.local(name)) else {
                    return None;
                };
                match self.lookup(sc.file, name)? {
                    Target::Std("env") => {
                        Value::Str((self.opts.env)(&member_key(member)).filter(|v| !v.is_empty())?)
                    }
                    Target::Std("run") => {
                        Value::Deferred(Box::new(Deferred::Run(member_key(member))))
                    }
                    Target::Package(pkg) => {
                        match self
                            .resolved
                            .packages
                            .get(pkg)?
                            .names
                            .get(&member_key(member))?
                        {
                            TopName::Decl(declared) => declared.value.clone()?,
                            TopName::Group(_) => return None,
                        }
                    }
                    _ => return None,
                }
            }
            _ => return None,
        })
    }

    /// Constant `decl`'s value, when it evaluated.
    pub(super) fn const_value(&self, decl: &ast::Decl) -> Option<&'a Value> {
        let site = self.sites.get(&key(decl))?;
        let resolved: &'a crate::resolve::Resolved<'a> = self.resolved;
        match resolved
            .packages
            .get(site.pkg)?
            .names
            .get(&decl.name.ident.name)?
        {
            TopName::Decl(declared) if std::ptr::eq(declared.decl, decl) => declared.value.as_ref(),
            _ => None,
        }
    }

    /// Every `run.<field>` `expr` reads, written or through a constant.
    pub(super) fn run_reads(&self, sc: &Scope<'a>, expr: &Expr, out: &mut Vec<RunRead>) {
        match &expr.kind {
            ExprKind::Str(lit) => {
                for part in &lit.parts {
                    if let StrPart::Interp(inner) = part {
                        self.run_reads(sc, inner, out);
                    }
                }
            }
            ExprKind::List(items) => {
                for item in items {
                    self.run_reads(sc, item, out);
                }
            }
            ExprKind::Map(entries) => {
                for entry in entries {
                    self.run_reads(sc, &entry.value, out);
                }
            }
            ExprKind::Paren(inner) | ExprKind::Unary { operand: inner, .. } => {
                self.run_reads(sc, inner, out);
            }
            ExprKind::Binary { lhs, rhs, .. } => {
                self.run_reads(sc, lhs, out);
                self.run_reads(sc, rhs, out);
            }
            ExprKind::Index { base, index } => {
                self.run_reads(sc, base, out);
                self.run_reads(sc, index, out);
            }
            ExprKind::Name(name) if sc.local(name).is_none() => {
                if let Some(Target::Decl { decl, .. }) = self.lookup(sc.file, name) {
                    self.const_reads(decl, expr.span, out);
                }
            }
            ExprKind::Field { .. } => {
                let (root, members) = flatten(expr);
                let (member, _) = members[0];
                let target = match &root.kind {
                    ExprKind::Name(name) if sc.local(name).is_none() => self.lookup(sc.file, name),
                    _ => None,
                };
                match target {
                    Some(Target::Std("run")) => out.push(RunRead {
                        field: member_key(member),
                        span: Span::new(root.span.start, member_span(member).end),
                        via: None,
                    }),
                    Some(Target::Package(pkg)) => {
                        let names = &self.resolved.packages[pkg].names;
                        if let Some(TopName::Decl(declared)) = names.get(&member_key(member)) {
                            self.const_reads(declared.decl, expr.span, out);
                        }
                    }
                    _ => self.run_reads(sc, root, out),
                }
            }
            _ => {}
        }
    }

    /// The `run.*` fields constant `decl` holds, read at `span`.
    pub(super) fn const_reads(&self, decl: &ast::Decl, span: Span, out: &mut Vec<RunRead>) {
        let Some(value) = self.const_value(decl) else {
            return;
        };
        let mut fields = Vec::new();
        run_fields(value, &mut fields);
        if fields.is_empty() {
            return;
        }
        let file = self.sites[&key(decl)].file;
        let via = format!(
            "{} {}",
            decl.name.ident.name,
            self.at(file, decl.name.ident.span)
        );
        for field in fields {
            out.push(RunRead {
                field,
                span,
                via: Some(via.clone()),
            });
        }
    }

    /// The package `file` belongs to.
    fn file_pkg(&self, file: FileId) -> Option<&'a str> {
        self.program
            .packages
            .iter()
            .find(|(_, p)| p.files.iter().any(|f| f.id == file))
            .map(|(name, _)| name.as_str())
    }

    // --- After the walk -----------------------------------------------------------------

    /// §9.4, §13.8, §14.7: the `run.*` fields code reads, and the agents it uses, judged
    /// per service slot over every proc the slot reaches.
    pub(super) fn reach(&mut self) {
        let mut graph: HashMap<Owner, Vec<DeclKey>> = HashMap::new();
        for (from, to) in &self.calls {
            graph.entry(*from).or_default().push(*to);
        }
        let mut reported: HashSet<(FileId, usize)> = HashSet::new();
        for i in 0..self.slots.len() {
            let mut owners: HashSet<Owner> = HashSet::from([Owner::Slot(i)]);
            let mut queue = vec![Owner::Slot(i)];
            while let Some(owner) = queue.pop() {
                for &to in graph.get(&owner).into_iter().flatten() {
                    if owners.insert(Owner::Proc(to)) {
                        queue.push(Owner::Proc(to));
                    }
                }
            }
            let slot = &self.slots[i];
            let service = &slot.service.name.ident;
            let service_at = self.at(slot.file, service.span);
            let mut diags = Vec::new();
            for (owner, file, read) in &self.runs {
                if !owners.contains(owner) {
                    continue;
                }
                let message = match read.field.as_str() {
                    "claim" if !slot.claims => {
                        "run.claim is valid only under a trigger that claims work".to_string()
                    }
                    "duration" | "cost" | "turns" if slot.timing != Timing::PostRun => {
                        format!("run.{} is valid only in a post-run hook", read.field)
                    }
                    _ => continue,
                };
                if !reported.insert((*file, read.span.start)) {
                    continue;
                }
                let mut diag = Diagnostic::error(read.span, message);
                if let Owner::Proc(proc) = owner {
                    diag = diag.note(format!(
                        "{} is called from {} of service \"{}\" {service_at}",
                        self.proc_name(*proc),
                        slot.key,
                        service.name
                    ));
                }
                diag = if read.field == "claim" {
                    diag.note(format!("service({}) claims nothing", slot.kind))
                } else {
                    diag.note(format!("{} is not a post-run hook", slot.key))
                };
                if let Some(via) = &read.via {
                    diag = diag.note(format!("it comes from constant {via}"));
                }
                diags.push((*file, diag));
            }
            if !slot.claims {
                for (owner, agent) in &self.agent_refs {
                    if !owners.contains(owner) {
                        continue;
                    }
                    let Some(claims) = self.agent_claims.get(agent) else {
                        continue;
                    };
                    let agent_name = &self.sites[agent].decl.name.ident.name;
                    for (file, read) in claims {
                        if !reported.insert((*file, read.span.start)) {
                            continue;
                        }
                        let mut diag = Diagnostic::error(
                            read.span,
                            "run.claim is valid only under a trigger that claims work",
                        )
                        .note(format!(
                            "agent \"{agent_name}\" is used by service \"{}\" {service_at}, and service({}) claims nothing",
                            service.name, slot.kind
                        ));
                        if let Some(via) = &read.via {
                            diag = diag.note(format!("it comes from constant {via}"));
                        }
                        diags.push((*file, diag));
                    }
                }
            }
            for (file, diag) in diags {
                self.push(file, diag);
            }
        }
    }

    /// §12.5: a service running more than one instance reserves `<identity>.0` to
    /// `<identity>.9`, which no other service may be.
    pub(super) fn copies(&mut self) {
        let resolved = self.resolved;
        let mut services: Vec<(&'a str, FileId, &'a ast::Decl)> = Vec::new();
        for names in resolved.packages.values() {
            for top in names.names.values() {
                let declared: Vec<&crate::resolve::Declared<'a>> = match top {
                    TopName::Decl(declared) => vec![declared],
                    TopName::Group(expansions) => expansions.values().collect(),
                };
                for d in declared {
                    if matches!(&d.decl.value, ast::DeclValue::Def(def) if def.kind == DefKind::Service)
                    {
                        services.push((d.identity.as_str(), d.file, d.decl));
                    }
                }
            }
        }
        let mut reserved: HashMap<String, (&'a str, FileId, &'a ast::Decl)> = HashMap::new();
        for &(identity, file, decl) in &services {
            if !self.copies_of(file, decl) {
                continue;
            }
            for i in 0..schema::MAX_INSTANCES {
                reserved.insert(format!("{identity}.{i}"), (identity, file, decl));
            }
        }
        for &(identity, file, decl) in &services {
            let Some(&(base, base_file, base_decl)) = reserved.get(identity) else {
                continue;
            };
            let note = format!(
                "\"{base}\" {} runs several instances, named {base}.0 to {base}.9",
                self.at(base_file, base_decl.name.ident.span)
            );
            self.push(
                file,
                Diagnostic::error(
                    decl.name.ident.span,
                    format!(
                        "service \"{identity}\" takes a name reserved for a copy of \"{base}\""
                    ),
                )
                .note(note),
            );
        }
    }

    /// Whether service `decl` runs more than one instance: `instances auto`, or 2 to 10.
    fn copies_of(&self, file: FileId, decl: &'a ast::Decl) -> bool {
        let ast::DeclValue::Def(def) = &decl.value else {
            return false;
        };
        let Some(instances) = def
            .body
            .iter()
            .flat_map(|b| &b.settings)
            .find(|s| s.key.name == "instances")
        else {
            return false;
        };
        let SettingValue::Expr(value) = &instances.value else {
            return false;
        };
        if is_word(value, "auto") {
            return true;
        }
        let sc = Scope::new(file, Site::Setting);
        matches!(
            self.load_value(&sc, value),
            Some(Value::Int(2..=schema::MAX_INSTANCES))
        )
    }

    /// §16.1, §16.3: each import of a provider plugin whose manifest has no schema, a
    /// proto 1 one, so the file can use none of it.
    pub(super) fn plugin_imports(&mut self) {
        let program = self.program;
        let files = program.packages.values().flat_map(|p| &p.files);
        for (file, import) in files.flat_map(|f| f.imports.plugins.iter().map(|i| (f.id, i))) {
            let name = &import.name;
            let provider = self
                .opts
                .installed
                .iter()
                .any(|p| &p.name == name && p.shape == PluginShape::Provider);
            if provider && self.opts.schemas.plugin(name).is_none() {
                self.push(
                    file,
                    Diagnostic::error(
                        import.span,
                        format!("plugin \"{name}\" has no proto 2 manifest"),
                    )
                    .note("a v2 config reads a plugin's kinds, actions and values from its proto 2 manifest")
                    .hint(format!("`afkd update {name}` once its author ships one")),
                );
            }
        }
    }

    /// §16.4: each installed companion's config file against its manifest's schema.
    pub(super) fn plugin_configs(&mut self) {
        let program = self.program;
        let entry = program
            .packages
            .get("main")
            .and_then(|p| p.files.first())
            .map(|f| f.id);
        for plugin in self
            .opts
            .installed
            .iter()
            .filter(|p| p.shape == PluginShape::Companion)
        {
            let name = &plugin.name;
            let schema = self
                .opts
                .schemas
                .plugin(name)
                .and_then(|p| p.config.as_ref());
            match (program.plugin_configs.get(name), schema) {
                (Some(file), None) => {
                    if let Some(id) = file.file {
                        self.push(
                            id,
                            Diagnostic::warning(
                                Span::default(),
                                format!("plugin {name} has no config schema, so this file is ignored"),
                            )
                            .hint("delete the file, or check the plugin's docs for where its settings go"),
                        );
                    }
                }
                (Some(file), Some(schema)) => {
                    let Some(id) = file.file else {
                        continue;
                    };
                    let site = BodySite {
                        what: format!("plugin {name}"),
                        span: Span::default(),
                        other: None,
                    };
                    for diagnostic in check_file(file, schema, &site, self.opts.env) {
                        self.diags.push(FileDiagnostic {
                            file: id,
                            diagnostic,
                        });
                    }
                }
                (None, Some(schema)) => {
                    let Some(entry) = entry else {
                        continue;
                    };
                    let path = plugin.config_path().map(|p| {
                        p.strip_prefix(&program.root)
                            .unwrap_or(&p)
                            .display()
                            .to_string()
                    });
                    for key in schema.keys.iter().filter(|k| k.required) {
                        let mut diag = Diagnostic::error(
                            Span::default(),
                            format!(
                                "missing required setting \"{}\" for plugin {name}, which has no config file",
                                key.name
                            ),
                        );
                        if let Some(path) = &path {
                            diag = diag.hint(format!("create {path} and set {} there", key.name));
                        }
                        self.push(entry, diag);
                    }
                }
                (None, None) => {}
            }
        }
    }
}

/// A kind [`find_kind`] found: what the IR calls it, and its schema.
pub(crate) struct FoundKind {
    pub(crate) kind: ir::Kind,
    pub(crate) schema: KindSchema,
}

/// Why [`find_kind`] found no kind.
pub(crate) enum KindFault {
    /// The resolver, the loader or the import check reported it: a compiled-in kind with
    /// more segments, or a plugin not imported, not installed, not a provider or without
    /// a proto 2 manifest.
    Reported,
    /// `K(leaf)` of a plugin that marks no main kind of the role; `kinds` are its kinds.
    NoMain { install: String, kinds: Vec<String> },
    /// `K(leaf.main)`, the main kind spelled out.
    Main,
    /// A kind of the other role: `service(leaf.worker)`.
    OtherRole,
    /// No such kind; `names` are the role's kinds as written.
    Unknown { install: String, names: Vec<String> },
}

/// Kind `kind` of an `agent(…)` (`role` [`DefKind::Agent`]) or `service(…)` in `file`: a
/// compiled-in kind, or a kind of a provider plugin the file imports (§16.3), with its
/// schema. The checker reports a fault; the IR builder only runs on a program with none.
pub(crate) fn find_kind(
    resolved: &Resolved<'_>,
    schemas: &dyn Schemas,
    file: FileId,
    role: DefKind,
    kind: &QName,
) -> Result<FoundKind, KindFault> {
    let first = kind.segments[0].name.as_str();
    let compiled: &[&str] = match role {
        DefKind::Agent => &AGENT_KINDS,
        _ => &TRIGGER_KINDS,
    };
    if compiled.contains(&first) {
        // A compiled-in kind with more segments is the resolver's.
        if kind.segments.len() > 1 {
            return Err(KindFault::Reported);
        }
        let schema = match role {
            DefKind::Agent => schema::agent(first).map(|settings| KindSchema {
                settings,
                ..KindSchema::default()
            }),
            _ => schema::trigger(first),
        };
        return schema
            .map(|schema| FoundKind {
                kind: ir::Kind::Builtin(first.to_string()),
                schema,
            })
            .ok_or(KindFault::Reported);
    }
    // Not imported, not installed, or not a provider: the resolver's or the loader's.
    // No schema: the import check's.
    let plugin = resolved
        .files
        .get(&file)
        .and_then(|scope| scope.plugins.get(first))
        .filter(|plugin| plugin.shape == Some(PluginShape::Provider))
        .ok_or(KindFault::Reported)?;
    let install = plugin.install.clone();
    let manifest = schemas.plugin(&install).ok_or(KindFault::Reported)?;
    let worker = role == DefKind::Agent;
    let (kinds, others) = if worker {
        (&manifest.workers, &manifest.triggers)
    } else {
        (&manifest.triggers, &manifest.workers)
    };
    let main = manifest.main.as_deref().filter(|m| kinds.contains_key(*m));
    let found = |name: &str| FoundKind {
        kind: ir::Kind::Plugin {
            install: install.clone(),
            kind: name.to_string(),
        },
        schema: schema::plugin_kind(&kinds[name], worker),
    };
    let spelled = || -> Vec<String> {
        kinds
            .keys()
            .map(|k| {
                if Some(k.as_str()) == main {
                    first.to_string()
                } else {
                    format!("{first}.{k}")
                }
            })
            .collect()
    };
    match kind.segments.as_slice() {
        [_] => match main {
            Some(main) => Ok(found(main)),
            None => Err(KindFault::NoMain {
                install: install.clone(),
                kinds: kinds.keys().cloned().collect(),
            }),
        },
        [_, second] => {
            let k = second.name.as_str();
            if Some(k) == main {
                Err(KindFault::Main)
            } else if kinds.contains_key(k) {
                Ok(found(k))
            } else if others.contains_key(k) {
                Err(KindFault::OtherRole)
            } else {
                Err(KindFault::Unknown {
                    install: install.clone(),
                    names: spelled(),
                })
            }
        }
        _ => Err(KindFault::Unknown {
            install: install.clone(),
            names: spelled(),
        }),
    }
}

/// `unknown K kind "written"`, with the nearest of the plugin's kinds `names`, each as
/// it is written.
fn unknown_plugin_kind(
    span: Span,
    written: &str,
    names: &[String],
    install: &str,
    what: &str,
) -> Diagnostic {
    let diag = Diagnostic::error(span, format!("unknown {what} kind \"{written}\""));
    if names.is_empty() {
        return diag.note(format!("plugin {install} provides no {what} kinds"));
    }
    let spellings: Vec<&str> = names.iter().map(String::as_str).collect();
    match nearest(written, &spellings) {
        Some(near) => diag.hint(format!("did you mean \"{near}\"?")),
        None => diag.note(format!("its {what} kinds are {}", names.join(", "))),
    }
}

/// `a` or `an` before `word`.
fn article(word: &str) -> String {
    if word.starts_with(['a', 'e', 'i', 'o', 'u']) {
        format!("an {word}")
    } else {
        format!("a {word}")
    }
}

/// Every `run.<field>` a value holds, once each, in order.
fn run_fields(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Deferred(deferred) => match &**deferred {
            Deferred::Run(field) => {
                if !out.contains(field) {
                    out.push(field.clone());
                }
            }
            Deferred::Interp(pieces) => {
                for piece in pieces {
                    if let Piece::Value(value) = piece {
                        run_fields(value, out);
                    }
                }
            }
            Deferred::Unary(_, value) => run_fields(value, out),
            Deferred::Binary(_, lhs, rhs) => {
                run_fields(lhs, out);
                run_fields(rhs, out);
            }
        },
        Value::List(items) => items.iter().for_each(|v| run_fields(v, out)),
        Value::Map(entries) => entries.values().for_each(|v| run_fields(v, out)),
        Value::Int(_) | Value::Bool(_) | Value::Str(_) | Value::Duration(_) => {}
    }
}

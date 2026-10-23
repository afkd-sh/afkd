//! The process-wide TUI keymap a top-level `keys { … }` block lowers onto. [`DEFAULT_KEYS`]
//! is the whole vocabulary: the stock keymap, the legal `(scope, action)` set and the
//! scope shape. A `keys` block patches the default, last definition winning per action.
//!
//! A collision is judged per dispatch context, the bindings live at one instant: an
//! `output` frame action folds into both panes, which never share a context. Contexts
//! stack by precedence, so a chord in a nearer context shadows the same chord further out
//! rather than colliding with it.

// The lowering half is reached only from the loader, which the wasm build lacks.
#![cfg_attr(target_family = "wasm", expect(dead_code))]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use crate::error::ConfigError;
use crate::report::Finding;
use crate::settings::{SettingsTree, SettingsValue};
use crate::warning::ConfigWarning;

/// A dispatch context a key binding applies in, the collision grain: two bindings collide
/// iff one key maps to two actions in one context. The `output` frame has no context of
/// its own; its actions fold into both panes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Ctx {
    Global,
    Overview,
    /// The overview's queue-lane rows. Consulted before `overview`, which is live at the same
    /// instant, so it shadows it, as `global` shadows every view.
    Queues,
    OutputTree,
    OutputLog,
    Info,
    Confirm,
}

/// A keymap scope: a named view or an `output` sub-pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    /// Process-global keys, live in every view (`quit`/`reload`/`help`).
    Global,
    /// The service overview list.
    Overview,
    /// The overview's queue-lane rows, live while the cursor sits on one; shadows
    /// [`Overview`](Scope::Overview).
    Queues,
    /// The output view's frame (focus, scope, back), active whichever pane is shown.
    Output,
    /// The output view's tree pane (active while the tree has focus).
    OutputTree,
    /// The output view's log pane (active while the log has focus).
    OutputLog,
    /// The service info view.
    Info,
    /// The confirm modal (accept/cancel).
    Confirm,
}

impl Scope {
    /// The dotted DSL name of this scope, for diagnostics (`output.tree`, `global`).
    fn dsl_name(self) -> &'static str {
        match self {
            Scope::Global => "global",
            Scope::Overview => "overview",
            Scope::Queues => "queues",
            Scope::Output => "output",
            Scope::OutputTree => "output.tree",
            Scope::OutputLog => "output.log",
            Scope::Info => "info",
            Scope::Confirm => "confirm",
        }
    }

    /// The dispatch contexts a binding in this scope is live in.
    fn contexts(self) -> &'static [Ctx] {
        match self {
            Scope::Global => &[Ctx::Global],
            Scope::Overview => &[Ctx::Overview],
            Scope::Queues => &[Ctx::Queues],
            Scope::Output => &[Ctx::OutputTree, Ctx::OutputLog],
            Scope::OutputTree => &[Ctx::OutputTree],
            Scope::OutputLog => &[Ctx::OutputLog],
            Scope::Info => &[Ctx::Info],
            Scope::Confirm => &[Ctx::Confirm],
        }
    }
}

/// A named key in the binding vocabulary (a bare word like `enter` / `pageup`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NamedKey {
    /// The up-arrow key.
    Up,
    /// The down-arrow key.
    Down,
    /// The left-arrow key.
    Left,
    /// The right-arrow key.
    Right,
    /// The enter/return key.
    Enter,
    /// The space bar (as a named key, distinct from a literal space glyph).
    Space,
    /// The escape key.
    Esc,
    /// The tab key.
    Tab,
    /// The page-up key.
    PageUp,
    /// The page-down key.
    PageDown,
    /// The backspace key.
    Backspace,
}

impl NamedKey {
    /// The bare DSL word for this key.
    fn token(self) -> &'static str {
        match self {
            NamedKey::Up => "up",
            NamedKey::Down => "down",
            NamedKey::Left => "left",
            NamedKey::Right => "right",
            NamedKey::Enter => "enter",
            NamedKey::Space => "space",
            NamedKey::Esc => "esc",
            NamedKey::Tab => "tab",
            NamedKey::PageUp => "pageup",
            NamedKey::PageDown => "pagedown",
            NamedKey::Backspace => "backspace",
        }
    }

    /// Parse a bare word into a named key, or `None` when the word is not one.
    fn from_token(s: &str) -> Option<NamedKey> {
        Some(match s {
            "up" => NamedKey::Up,
            "down" => NamedKey::Down,
            "left" => NamedKey::Left,
            "right" => NamedKey::Right,
            "enter" => NamedKey::Enter,
            "space" => NamedKey::Space,
            "esc" => NamedKey::Esc,
            "tab" => NamedKey::Tab,
            "pageup" => NamedKey::PageUp,
            "pagedown" => NamedKey::PageDown,
            "backspace" => NamedKey::Backspace,
            _ => return None,
        })
    }
}

/// The physical key of a [`KeyChord`]: a named key or a single printable char.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KeyToken {
    /// A named key from the closed vocabulary (`enter`, `up`, …).
    Named(NamedKey),
    /// A single ASCII-printable char (`q`, `?`, `/`).
    Char(char),
}

/// One binding: a physical key, optionally with a `ctrl` modifier; one step, no sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeyChord {
    /// Whether the `ctrl` modifier is held.
    pub ctrl: bool,
    /// The physical key.
    pub key: KeyToken,
}

impl KeyChord {
    /// The DSL spelling of this chord (`ctrl-c`, `enter`, `q`), for diagnostics.
    fn render(self) -> String {
        let key = match self.key {
            KeyToken::Named(n) => n.token().to_string(),
            KeyToken::Char(c) => c.to_string(),
        };
        if self.ctrl {
            format!("ctrl-{key}")
        } else {
            key
        }
    }
}

/// Why [`parse_chord`] rejected an atom, which the caller maps to a [`ConfigError`].
enum ChordError {
    /// A quoted atom containing a space (`"g g"`), a sequence.
    Sequence,
    /// A `ctrl-` chord whose key is an uppercase ASCII letter (`ctrl-U`).
    CtrlUppercase,
    /// Not a named key, single printable char, or `ctrl-<key>` chord.
    Unknown,
}

/// Parse one binding atom into a [`KeyChord`]: an optional `ctrl-` prefix, then a named
/// key or one ASCII-printable char.
fn parse_chord(atom: &str) -> Result<KeyChord, ChordError> {
    if atom.chars().any(char::is_whitespace) {
        return Err(ChordError::Sequence);
    }
    let (ctrl, rest) = match atom.strip_prefix("ctrl-") {
        Some(rest) => (true, rest),
        None => (false, atom),
    };
    let key = parse_key_token(rest)?;
    // `ctrl-U` is Ctrl+Shift+u, which no terminal tells from Ctrl+u, so no keystroke
    // can match it. Checked after the token maps, so `ctrl-nope` still reports
    // unknown, and only for letters, which alone carry case.
    if ctrl && matches!(key, KeyToken::Char(c) if c.is_ascii_uppercase()) {
        return Err(ChordError::CtrlUppercase);
    }
    Ok(KeyChord { ctrl, key })
}

/// Map the key part of an atom (after any `ctrl-` prefix) to a [`KeyToken`]: a
/// named key first, else a lone ASCII-printable char, else unknown.
fn parse_key_token(s: &str) -> Result<KeyToken, ChordError> {
    if let Some(named) = NamedKey::from_token(s) {
        return Ok(KeyToken::Named(named));
    }
    let mut chars = s.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_graphic() => Ok(KeyToken::Char(c)),
        _ => Err(ChordError::Unknown),
    }
}

/// The stock keymap, `(scope, action, binding)` rows whose binding is alternative atoms
/// (`q ctrl-c` means either). The single source of the default, the legal actions and the
/// scope shape; it always parses, so `Default` is infallible.
const DEFAULT_KEYS: &[(Scope, &str, &str)] = &[
    // global
    (Scope::Global, "quit", "q ctrl-c"),
    (Scope::Global, "reload", "ctrl-r"),
    (Scope::Global, "help", "?"),
    // overview
    (Scope::Overview, "service_start", "s"),
    (Scope::Overview, "service_stop", "x"),
    (Scope::Overview, "service_run", "t"),
    (Scope::Overview, "service_restart", "r"),
    (Scope::Overview, "service_peek", "enter space"),
    (Scope::Overview, "show_output", "o"),
    (Scope::Overview, "show_info", "i"),
    (Scope::Overview, "group_collapse", "h left"),
    (Scope::Overview, "group_expand", "l right"),
    (Scope::Overview, "group_collapse_all", "H"),
    (Scope::Overview, "group_expand_all", "L"),
    (Scope::Overview, "view", "v"),
    (Scope::Overview, "up", "k up"),
    (Scope::Overview, "down", "j down"),
    (Scope::Overview, "first", "g"),
    (Scope::Overview, "last", "G"),
    (Scope::Overview, "filter", "/"),
    (Scope::Overview, "filter_clear", "esc"),
    (Scope::Overview, "filter_busy", "b"),
    (Scope::Overview, "queue_widen", "+"),
    (Scope::Overview, "queue_narrow", "-"),
    // queues: `h`/`l` shadow the overview's group fold.
    (Scope::Queues, "narrow", "h left"),
    (Scope::Queues, "widen", "l right"),
    // output frame
    (Scope::Output, "focus_next", "tab"),
    (Scope::Output, "scope", "s"),
    (Scope::Output, "back", "o esc"),
    // output.tree
    (Scope::OutputTree, "up", "k up"),
    (Scope::OutputTree, "down", "j down"),
    (Scope::OutputTree, "toggle", "enter space"),
    (Scope::OutputTree, "collapse", "h left"),
    (Scope::OutputTree, "expand", "l right"),
    (Scope::OutputTree, "first", "g"),
    (Scope::OutputTree, "follow", "f"),
    (Scope::OutputTree, "follow_frontier", "G"),
    (Scope::OutputTree, "expand_all", "L"),
    (Scope::OutputTree, "collapse_all", "H"),
    // output.log
    (Scope::OutputLog, "up", "k up"),
    (Scope::OutputLog, "down", "j down"),
    (Scope::OutputLog, "half_up", "ctrl-u"),
    (Scope::OutputLog, "half_down", "ctrl-d"),
    (Scope::OutputLog, "page_up", "pageup"),
    (Scope::OutputLog, "page_down", "pagedown"),
    (Scope::OutputLog, "top", "g"),
    (Scope::OutputLog, "bottom", "G"),
    (Scope::OutputLog, "follow", "f"),
    // info
    (Scope::Info, "back", "i esc"),
    // confirm
    (Scope::Confirm, "accept", "y"),
    (Scope::Confirm, "cancel", "n esc"),
];

/// The process-wide TUI keymap: which chords fire which action, per [`Scope`]. An action
/// is always a [`DEFAULT_KEYS`] string, never a user's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keymap {
    /// The bindings, in a deterministic map so two keymaps compare equal iff they bind alike.
    bindings: BTreeMap<(Scope, &'static str), Vec<KeyChord>>,
}

impl Default for Keymap {
    fn default() -> Self {
        let mut bindings = BTreeMap::new();
        for &(scope, action, binding) in DEFAULT_KEYS {
            let chords: Vec<KeyChord> = binding
                .split_whitespace()
                .map(|atom| {
                    parse_chord(atom).unwrap_or_else(|_| {
                        panic!("DEFAULT_KEYS binding `{binding}` has an unparseable atom `{atom}`")
                    })
                })
                .collect();
            debug_assert!(
                !chords.is_empty(),
                "DEFAULT_KEYS row `{action}` has an empty binding"
            );
            bindings.insert((scope, action), chords);
        }
        Keymap { bindings }
    }
}

impl Keymap {
    /// The chords bound to `action` in `scope`, or an empty slice.
    pub fn chords(&self, scope: Scope, action: &str) -> &[KeyChord] {
        self.bindings
            .iter()
            .find(|((s, a), _)| *s == scope && *a == action)
            .map(|(_, chords)| chords.as_slice())
            .unwrap_or(&[])
    }

    /// The action `chord` fires in `scope`, or `None`; a merged keymap holds no collision, so
    /// at most one action owns it.
    pub fn action_for(&self, scope: Scope, chord: KeyChord) -> Option<&'static str> {
        self.bindings
            .iter()
            .find(|((s, _), chords)| *s == scope && chords.contains(&chord))
            .map(|((_, a), _)| *a)
    }
}

/// The atoms a binding entry carries: a scalar is one atom, a list many, a bare key none.
fn entry_atoms(value: Option<&SettingsValue>) -> Vec<String> {
    match value {
        Some(SettingsValue::Scalar(s)) => vec![s.clone()],
        Some(SettingsValue::List(items)) => items.clone(),
        None => Vec::new(),
    }
}

/// The top-level scope a DSL block name denotes, or `None` when unrecognized.
fn scope_from_dsl(name: &str) -> Option<Scope> {
    Some(match name {
        "global" => Scope::Global,
        "overview" => Scope::Overview,
        "queues" => Scope::Queues,
        "output" => Scope::Output,
        "info" => Scope::Info,
        "confirm" => Scope::Confirm,
        _ => return None,
    })
}

/// The sub-scope a name denotes inside `parent`, or `None` when `parent` has no
/// such sub-block (only `output` has `tree`/`log`).
fn sub_scope_from_dsl(parent: Scope, name: &str) -> Option<Scope> {
    match (parent, name) {
        (Scope::Output, "tree") => Some(Scope::OutputTree),
        (Scope::Output, "log") => Some(Scope::OutputLog),
        _ => None,
    }
}

/// Resolve `name` against the legal-action allowlist for `scope`, returning the
/// table's `&'static str` on a hit (so action identity is always a table string).
fn resolve_action(scope: Scope, name: &str) -> Option<&'static str> {
    DEFAULT_KEYS
        .iter()
        .find(|(s, a, _)| *s == scope && *a == name)
        .map(|(_, a, _)| *a)
}

/// One resolved binding update from a `keys` block: an action in a scope gets a new
/// chord list, located at the action line for diagnostics.
struct Update {
    scope: Scope,
    action: &'static str,
    chords: Vec<KeyChord>,
    line: usize,
}

/// Lower the `keys { … }` block, written in `file`, onto the default keymap: reject
/// within-block collisions, then merge each update, warning on a steal. The keymap is
/// meaningful only when no error was raised.
pub(crate) fn lower_keymap(
    keys: Option<&SettingsTree>,
    file: &Path,
    errors: &mut Vec<Finding>,
    warnings: &mut Vec<ConfigWarning>,
) -> Keymap {
    let mut merger = Merger::seeded();
    if let Some(keys) = keys {
        let updates = walk_block(keys, file, errors);
        check_within_block(&updates, file, errors);
        for update in updates {
            merger.merge(update, file, warnings);
        }
    }
    merger.keymap
}

/// Walk a `keys { … }` block into a flat list of binding updates, pushing a
/// [`ConfigError::KeyUnknownScope`] for each unrecognized top-level block name.
fn walk_block(tree: &SettingsTree, file: &Path, errors: &mut Vec<Finding>) -> Vec<Update> {
    let mut updates = Vec::new();
    for entry in tree.entries() {
        match scope_from_dsl(&entry.key) {
            Some(scope) => {
                if let Some(block) = &entry.block {
                    walk_scope(scope, block, file, errors, &mut updates);
                }
            }
            None => push(
                errors,
                file,
                ConfigError::KeyUnknownScope {
                    scope: entry.key.clone(),
                    line: entry.line,
                },
            ),
        }
    }
    updates
}

/// Walk one scope's body: a known sub-scope name with a block recurses; anything else is
/// an action line.
fn walk_scope(
    scope: Scope,
    block: &SettingsTree,
    file: &Path,
    errors: &mut Vec<Finding>,
    updates: &mut Vec<Update>,
) {
    for entry in block.entries() {
        if let Some(sub) = sub_scope_from_dsl(scope, &entry.key) {
            if let Some(sub_block) = &entry.block {
                walk_scope(sub, sub_block, file, errors, updates);
                continue;
            }
        }
        let Some(action) = resolve_action(scope, &entry.key) else {
            push(
                errors,
                file,
                ConfigError::KeyUnknownAction {
                    scope: scope.dsl_name().to_string(),
                    action: entry.key.clone(),
                    line: entry.line,
                },
            );
            continue;
        };
        let mut chords = Vec::new();
        let mut ok = true;
        for atom in entry_atoms(entry.value.as_ref()) {
            match parse_chord(&atom) {
                Ok(chord) => chords.push(chord),
                Err(ChordError::Sequence) => {
                    ok = false;
                    push(
                        errors,
                        file,
                        ConfigError::KeySequenceUnsupported {
                            atom,
                            line: entry.line,
                        },
                    );
                }
                Err(ChordError::CtrlUppercase) => {
                    ok = false;
                    push(
                        errors,
                        file,
                        ConfigError::KeyCtrlUppercase {
                            chord: atom,
                            line: entry.line,
                        },
                    );
                }
                Err(ChordError::Unknown) => {
                    ok = false;
                    push(
                        errors,
                        file,
                        ConfigError::KeyUnknownToken {
                            token: atom,
                            line: entry.line,
                        },
                    );
                }
            }
        }
        if ok {
            updates.push(Update {
                scope,
                action,
                chords,
                line: entry.line,
            });
        }
    }
}

/// Reject a chord bound to two different actions in one context within one block,
/// reported once even when an `output` frame chord spans both panes.
fn check_within_block(updates: &[Update], file: &Path, errors: &mut Vec<Finding>) {
    let mut per_ctx: HashMap<Ctx, HashMap<KeyChord, &'static str>> = HashMap::new();
    let mut reported: HashSet<KeyChord> = HashSet::new();
    for update in updates {
        for chord in dedup_chords(&update.chords) {
            for &ctx in update.scope.contexts() {
                let seen = per_ctx.entry(ctx).or_default();
                match seen.get(&chord) {
                    Some(&first) if first != update.action => {
                        if reported.insert(chord) {
                            push(
                                errors,
                                file,
                                ConfigError::KeyCollision {
                                    key: chord.render(),
                                    first: first.to_string(),
                                    second: update.action.to_string(),
                                    scope: update.scope.dsl_name().to_string(),
                                    line: update.line,
                                },
                            );
                        }
                    }
                    Some(_) => {}
                    None => {
                        seen.insert(chord, update.action);
                    }
                }
            }
        }
    }
}

/// The merge's working state: the keymap plus a per-context `chord → owner` view kept in
/// lockstep, so a steal is seen as each chord is assigned.
struct Merger {
    keymap: Keymap,
    ctx: HashMap<Ctx, HashMap<KeyChord, (Scope, &'static str)>>,
}

impl Merger {
    /// Seed the merger from the stock default.
    fn seeded() -> Self {
        let keymap = Keymap::default();
        let mut ctx: HashMap<Ctx, HashMap<KeyChord, (Scope, &'static str)>> = HashMap::new();
        for (&(scope, action), chords) in &keymap.bindings {
            for chord in chords {
                for &c in scope.contexts() {
                    ctx.entry(c).or_default().insert(*chord, (scope, action));
                }
            }
        }
        Merger { keymap, ctx }
    }

    /// Merge one update, last writer wins, warning for each chord taken from a different
    /// action. Rebinding the same action steals nothing.
    fn merge(&mut self, update: Update, file: &Path, warnings: &mut Vec<ConfigWarning>) {
        let owner = (update.scope, update.action);
        let ctxs = update.scope.contexts();
        let new_chords = dedup_chords(&update.chords);

        // A same-action rebind must not steal from itself.
        if let Some(prior) = self.keymap.bindings.get(&owner).cloned() {
            for &c in ctxs {
                if let Some(map) = self.ctx.get_mut(&c) {
                    for chord in &prior {
                        if map.get(chord) == Some(&owner) {
                            map.remove(chord);
                        }
                    }
                }
            }
        }

        for chord in &new_chords {
            for &c in ctxs {
                let loser = self.ctx.get(&c).and_then(|m| m.get(chord)).copied();
                if let Some(loser) = loser {
                    if loser != owner {
                        let steal = ConfigWarning::KeySteal {
                            key: chord.render(),
                            loser: loser.1.to_string(),
                            winner: update.action.to_string(),
                            scope: update.scope.dsl_name().to_string(),
                            line: update.line,
                            file: file.to_path_buf(),
                        };
                        if !warnings.contains(&steal) {
                            warnings.push(steal);
                        }
                        // The loser loses the chord in the map and in every context.
                        if let Some(chords) = self.keymap.bindings.get_mut(&loser) {
                            chords.retain(|k| k != chord);
                        }
                        for &lc in loser.0.contexts() {
                            if let Some(map) = self.ctx.get_mut(&lc) {
                                if map.get(chord) == Some(&loser) {
                                    map.remove(chord);
                                }
                            }
                        }
                    }
                }
                self.ctx.entry(c).or_default().insert(*chord, owner);
            }
        }

        self.keymap.bindings.insert(owner, new_chords);
    }
}

/// The chords of an update in order, with duplicates dropped (a single action listing
/// the same chord twice is not a collision with itself).
fn dedup_chords(chords: &[KeyChord]) -> Vec<KeyChord> {
    let mut seen = HashSet::new();
    chords
        .iter()
        .filter(|c| seen.insert(**c))
        .copied()
        .collect()
}

/// Push a semantic fault located at `file`.
fn push(errors: &mut Vec<Finding>, file: &Path, error: ConfigError) {
    errors.push(Finding {
        file: file.to_path_buf(),
        error,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a chord for terse assertions: `chord("k")`, `chord("ctrl-u")`, `chord("enter")`.
    fn chord(atom: &str) -> KeyChord {
        parse_chord(atom).unwrap_or_else(|_| panic!("`{atom}` is a valid chord"))
    }

    /// The default keymap round-trips the whole `DEFAULT_KEYS` table: every
    /// `(scope, action)` yields exactly the parsed chords of its binding string.
    #[test]
    fn default_round_trips_the_table() {
        let keymap = Keymap::default();
        for &(scope, action, binding) in DEFAULT_KEYS {
            let expected: Vec<KeyChord> = binding.split_whitespace().map(chord).collect();
            assert_eq!(
                keymap.chords(scope, action),
                expected.as_slice(),
                "{}.{action}",
                scope.dsl_name()
            );
        }
        // Spot-check a chord, a multi-alternative, and a named key.
        assert_eq!(
            keymap.chords(Scope::Global, "quit"),
            &[chord("q"), chord("ctrl-c")]
        );
        assert_eq!(
            keymap.chords(Scope::Overview, "service_peek"),
            &[chord("enter"), chord("space")]
        );
        assert_eq!(
            keymap.chords(Scope::OutputLog, "half_up"),
            &[chord("ctrl-u")]
        );
    }

    /// `action_for` is the exact inverse of the table: every chord of every
    /// `(scope, action, binding)` row resolves back to that action in its scope, and an
    /// unbound chord resolves to `None`.
    #[test]
    fn action_for_round_trips_the_table() {
        let keymap = Keymap::default();
        for &(scope, action, binding) in DEFAULT_KEYS {
            for atom in binding.split_whitespace() {
                assert_eq!(
                    keymap.action_for(scope, chord(atom)),
                    Some(action),
                    "{}.{action} chord `{atom}`",
                    scope.dsl_name()
                );
            }
        }
        // A chord bound in no scope resolves to nothing (`z` is unbound in the overview).
        assert_eq!(keymap.action_for(Scope::Overview, chord("z")), None);
        // A chord bound in one scope is not falsely found in another: `ctrl-u` half-pages
        // the log but is unbound in the overview.
        assert_eq!(
            keymap.action_for(Scope::OutputLog, chord("ctrl-u")),
            Some("half_up")
        );
        assert_eq!(keymap.action_for(Scope::Overview, chord("ctrl-u")), None);
        // ADR-0066 amendment: the overview's view toggle lives on `v`, and `f` — which used to
        // carry it — is unbound there (no alias, ADR-0069) while staying `follow` in the two
        // output scopes.
        assert_eq!(
            keymap.action_for(Scope::Overview, chord("v")),
            Some("view"),
            "`v` toggles the overview's view"
        );
        assert_eq!(
            keymap.action_for(Scope::Overview, chord("f")),
            None,
            "`f` is unbound in the overview"
        );
        for scope in [Scope::OutputTree, Scope::OutputLog] {
            assert_eq!(keymap.action_for(scope, chord("f")), Some("follow"));
        }
    }

    /// `parse_chord` accepts named keys, single ASCII chars, and `ctrl-<key>`
    /// chords, and rejects a non-ASCII char, a multi-char word, a space atom, and
    /// an uppercase-lettered `ctrl-` chord.
    #[test]
    fn parse_chord_accepts_the_vocabulary_and_rejects_the_rest() {
        assert_eq!(
            chord("enter"),
            KeyChord {
                ctrl: false,
                key: KeyToken::Named(NamedKey::Enter)
            }
        );
        assert_eq!(
            chord("?"),
            KeyChord {
                ctrl: false,
                key: KeyToken::Char('?')
            }
        );
        assert_eq!(
            chord("ctrl-u"),
            KeyChord {
                ctrl: true,
                key: KeyToken::Char('u')
            }
        );
        // A non-ASCII printable char is not a valid single-char key.
        assert!(matches!(parse_chord("£"), Err(ChordError::Unknown)));
        // A bareword that is neither a named key nor a single char.
        assert!(matches!(parse_chord("nope"), Err(ChordError::Unknown)));
        assert!(matches!(parse_chord("ctrl-nope"), Err(ChordError::Unknown)));
        // A space-containing atom is a (deferred) sequence.
        assert!(matches!(parse_chord("g g"), Err(ChordError::Sequence)));

        // A `ctrl-` chord naming an uppercase letter is unpressable — the terminal
        // sends Ctrl+Shift+u as the byte it sends for Ctrl+u — so it is refused,
        // rather than silently lowered onto the working chord beside it.
        for atom in ["ctrl-U", "ctrl-Q", "ctrl-C", "ctrl-Z"] {
            assert!(
                matches!(parse_chord(atom), Err(ChordError::CtrlUppercase)),
                "`{atom}` should be refused as an unpressable chord"
            );
        }
        // …while every stock ctrl chord, and the case-less boundary cases, still parse.
        // The digit/punctuation ones prove the guard is `is_ascii_uppercase`, not
        // "anything that is not lowercase" — they carry no case to get wrong.
        for atom in ["ctrl-u", "ctrl-c", "ctrl-r", "ctrl-x", "ctrl-?", "ctrl-1"] {
            let rest = atom.strip_prefix("ctrl-").unwrap();
            assert_eq!(
                parse_chord(atom).ok(),
                Some(KeyChord {
                    ctrl: true,
                    key: KeyToken::Char(rest.chars().next().unwrap()),
                }),
                "`{atom}` should still parse"
            );
        }
        assert_eq!(
            chord("ctrl-space"),
            KeyChord {
                ctrl: true,
                key: KeyToken::Named(NamedKey::Space)
            }
        );
        // A named key needs no case guard of its own: `NamedKey::from_token` matches
        // lowercase words only, so `ctrl-Enter` was already an unknown token.
        assert!(matches!(
            parse_chord("ctrl-Enter"),
            Err(ChordError::Unknown)
        ));
        // A bare uppercase char is a different physical key, not a modifier spelling —
        // it stays legal.
        assert_eq!(
            chord("Q"),
            KeyChord {
                ctrl: false,
                key: KeyToken::Char('Q')
            }
        );
    }

    /// A chord renders back to its DSL spelling (for the collision/steal messages).
    #[test]
    fn chord_renders_its_dsl_spelling() {
        assert_eq!(chord("q").render(), "q");
        assert_eq!(chord("ctrl-c").render(), "ctrl-c");
        assert_eq!(chord("enter").render(), "enter");
        assert_eq!(chord("?").render(), "?");
    }

    /// Every [`NamedKey`] — kept exhaustive by the `match` in the test below, which a
    /// new variant fails to compile until its author adds an arm **and** a row here.
    const ALL_NAMED_KEYS: [NamedKey; 11] = [
        NamedKey::Up,
        NamedKey::Down,
        NamedKey::Left,
        NamedKey::Right,
        NamedKey::Enter,
        NamedKey::Space,
        NamedKey::Esc,
        NamedKey::Tab,
        NamedKey::PageUp,
        NamedKey::PageDown,
        NamedKey::Backspace,
    ];

    /// Every [`Scope`] — same forcing shape as [`ALL_NAMED_KEYS`].
    const ALL_SCOPES: [Scope; 8] = [
        Scope::Global,
        Scope::Overview,
        Scope::Queues,
        Scope::Output,
        Scope::OutputTree,
        Scope::OutputLog,
        Scope::Info,
        Scope::Confirm,
    ];

    /// The whole vocabulary round-trips its DSL spelling, not the three keys the
    /// neighbouring tests sample. For **every** named key the rendered chord parses
    /// back to itself (bare and under `ctrl-`), and for **every** scope the dotted
    /// `dsl_name` a diagnostic prints is the name that resolves back to that scope —
    /// so an operator can paste a collision message's scope straight into a
    /// `keys { … }` block.
    #[test]
    fn every_named_key_and_scope_round_trips_its_dsl_spelling() {
        let mut tokens = HashSet::new();
        for key in ALL_NAMED_KEYS {
            // The forcing function: a new `NamedKey` variant fails to compile here
            // until it is also added to `ALL_NAMED_KEYS`.
            match key {
                NamedKey::Up
                | NamedKey::Down
                | NamedKey::Left
                | NamedKey::Right
                | NamedKey::Enter
                | NamedKey::Space
                | NamedKey::Esc
                | NamedKey::Tab
                | NamedKey::PageUp
                | NamedKey::PageDown
                | NamedKey::Backspace => {}
            }
            let token = key.token();
            assert!(
                tokens.insert(token),
                "`{token}` is the token of two named keys"
            );
            assert_eq!(
                NamedKey::from_token(token),
                Some(key),
                "from_token({token})"
            );
            for ctrl in [false, true] {
                let chord = KeyChord {
                    ctrl,
                    key: KeyToken::Named(key),
                };
                assert_eq!(parse_chord(&chord.render()).ok(), Some(chord), "{token}");
            }
        }

        let mut names = HashSet::new();
        for scope in ALL_SCOPES {
            match scope {
                Scope::Global
                | Scope::Overview
                | Scope::Queues
                | Scope::Output
                | Scope::OutputTree
                | Scope::OutputLog
                | Scope::Info
                | Scope::Confirm => {}
            }
            let name = scope.dsl_name();
            assert!(names.insert(name), "`{name}` is the name of two scopes");
            // `output.tree` resolves head-then-tail, exactly as `walk_block` does.
            let (head, sub) = match name.split_once('.') {
                Some((head, sub)) => (head, Some(sub)),
                None => (name, None),
            };
            let parent = scope_from_dsl(head)
                .unwrap_or_else(|| panic!("`{head}` is not a resolvable scope name"));
            let resolved = match sub {
                Some(sub) => sub_scope_from_dsl(parent, sub)
                    .unwrap_or_else(|| panic!("`{sub}` is not a sub-scope of `{head}`")),
                None => parent,
            };
            assert_eq!(resolved, scope, "`{name}` resolved to the wrong scope");
        }
    }
}

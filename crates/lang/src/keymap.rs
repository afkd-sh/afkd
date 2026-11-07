//! The process-wide TUI keymap. [`DEFAULT_KEYS`] is the whole vocabulary: the stock keymap,
//! the legal `(scope, action)` set and the scope shape. `afkd top`'s keys are built in, so
//! every keymap the dashboard runs is the [`Default`]; the `testutil` feature adds a rebound
//! one, which a test uses to prove a surface reads its keys from the keymap.

use std::collections::BTreeMap;
#[cfg(any(test, feature = "testutil"))]
use std::collections::HashMap;

/// A dispatch context a key binding applies in, the collision grain: two bindings collide
/// iff one key maps to two actions in one context. The `output` frame has no context of
/// its own; its actions fold into both panes.
#[cfg(any(test, feature = "testutil"))]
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

#[cfg(any(test, feature = "testutil"))]
impl Scope {
    /// The dispatch contexts a binding in this scope is live in.
    fn contexts(self) -> &'static [Ctx] {
        match self {
            Self::Global => &[Ctx::Global],
            Self::Overview => &[Ctx::Overview],
            Self::Queues => &[Ctx::Queues],
            Self::Output => &[Ctx::OutputTree, Ctx::OutputLog],
            Self::OutputTree => &[Ctx::OutputTree],
            Self::OutputLog => &[Ctx::OutputLog],
            Self::Info => &[Ctx::Info],
            Self::Confirm => &[Ctx::Confirm],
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
    /// Parses a bare word into a named key, or `None` when the word is not one.
    fn from_token(s: &str) -> Option<Self> {
        Some(match s {
            "up" => Self::Up,
            "down" => Self::Down,
            "left" => Self::Left,
            "right" => Self::Right,
            "enter" => Self::Enter,
            "space" => Self::Space,
            "esc" => Self::Esc,
            "tab" => Self::Tab,
            "pageup" => Self::PageUp,
            "pagedown" => Self::PageDown,
            "backspace" => Self::Backspace,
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

/// Why [`parse_chord`] rejected an atom.
enum ChordError {
    /// A quoted atom containing a space (`"g g"`), a sequence.
    Sequence,
    /// A `ctrl-` chord whose key is an uppercase ASCII letter (`ctrl-U`).
    CtrlUppercase,
    /// Not a named key, single printable char, or `ctrl-<key>` chord.
    Unknown,
}

/// Parses one binding atom into a [`KeyChord`]: an optional `ctrl-` prefix, then a named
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

/// Maps the key part of an atom (after any `ctrl-` prefix) to a [`KeyToken`]: a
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
        Self { bindings }
    }
}

impl Keymap {
    /// The chords bound to `action` in `scope`, or an empty slice.
    #[must_use]
    pub fn chords(&self, scope: Scope, action: &str) -> &[KeyChord] {
        self.bindings
            .iter()
            .find(|((s, a), _)| *s == scope && *a == action)
            .map_or(&[], |(_, chords)| chords.as_slice())
    }

    /// The action `chord` fires in `scope`, or `None`; a keymap holds no collision, so at most
    /// one action owns it.
    #[must_use]
    pub fn action_for(&self, scope: Scope, chord: KeyChord) -> Option<&'static str> {
        self.bindings
            .iter()
            .find(|((s, _), chords)| *s == scope && chords.contains(&chord))
            .map(|((_, a), _)| *a)
    }
}

#[cfg(any(test, feature = "testutil"))]
impl Keymap {
    /// The default keymap with each row's `(scope, action)` bound to its chords alone, an
    /// empty list unbinding it: a test's keymap, never the dashboard's.
    ///
    /// # Panics
    ///
    /// Panics when a row names an action its scope does not have, when a chord does not
    /// parse, and when a chord ends up bound to two actions live in one context, so at most
    /// one action owns a chord, as [`action_for`](Self::action_for) reads it.
    #[must_use]
    pub fn rebound(rows: &[(Scope, &str, &[&str])]) -> Self {
        let mut keymap = Self::default();
        for &(scope, action, atoms) in rows {
            let (_, action, _) = DEFAULT_KEYS
                .iter()
                .find(|(s, a, _)| *s == scope && *a == action)
                .unwrap_or_else(|| panic!("{scope:?} has no action `{action}`"));
            let chords = atoms
                .iter()
                .map(|atom| parse_chord(atom).unwrap_or_else(|_| panic!("`{atom}` is not a chord")))
                .collect();
            keymap.bindings.insert((scope, action), chords);
        }
        let mut owners: HashMap<(Ctx, KeyChord), (Scope, &str)> = HashMap::new();
        for (&owner, chords) in &keymap.bindings {
            for &chord in chords {
                for &ctx in owner.0.contexts() {
                    if let Some(other) = owners.insert((ctx, chord), owner) {
                        assert!(
                            other == owner,
                            "{chord:?} is bound to both {other:?} and {owner:?} in {ctx:?}"
                        );
                    }
                }
            }
        }
        keymap
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a chord for terse assertions: `chord("k")`, `chord("ctrl-u")`, `chord("enter")`.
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
                "{scope:?}.{action}"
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
                    "{scope:?}.{action} chord `{atom}`"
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
        // ADR-0066 amendment: the overview's view toggle lives on `v`, and `f` is unbound
        // there (no alias, ADR-0069) while staying `follow` in the two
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

    /// A rebound keymap moves only the actions its rows name: the rebound action answers its
    /// new chord and not its old one, an empty row unbinds, and every other action keeps
    /// its stock chords.
    #[test]
    fn rebound_moves_only_the_named_actions() {
        let keymap = Keymap::rebound(&[
            (Scope::Overview, "view", &["F"]),
            (Scope::Global, "help", &[]),
        ]);
        assert_eq!(keymap.action_for(Scope::Overview, chord("F")), Some("view"));
        assert_eq!(keymap.action_for(Scope::Overview, chord("v")), None);
        assert_eq!(keymap.chords(Scope::Global, "help"), &[] as &[KeyChord]);
        let stock = Keymap::default();
        for &(scope, action, _) in DEFAULT_KEYS {
            if (scope, action) != (Scope::Overview, "view")
                && (scope, action) != (Scope::Global, "help")
            {
                assert_eq!(
                    keymap.chords(scope, action),
                    stock.chords(scope, action),
                    "{scope:?}.{action}"
                );
            }
        }
    }

    /// A rebind onto a chord another action keeps in the same context is refused, and so is
    /// an `output` frame chord that lands on a pane action: the frame is live in both panes.
    #[test]
    fn rebound_refuses_a_chord_two_actions_own() {
        for rows in [
            &[(Scope::Overview, "view", &["s"][..])][..],
            &[(Scope::Output, "scope", &["f"][..])][..],
        ] {
            let refused = std::panic::catch_unwind(|| Keymap::rebound(rows));
            assert!(
                refused.is_err(),
                "{rows:?} binds a chord twice in one context"
            );
        }
        // A chord one context shadows in another is no collision: the queue rows' `h`
        // stays beside the overview's.
        let keymap = Keymap::rebound(&[(Scope::Queues, "narrow", &["h"])]);
        assert_eq!(keymap.action_for(Scope::Queues, chord("h")), Some("narrow"));
        assert_eq!(
            keymap.action_for(Scope::Overview, chord("h")),
            Some("group_collapse")
        );
    }
}

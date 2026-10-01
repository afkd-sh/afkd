//! **Pure** key-glyph seam (no TTY, **no `ratatui`**): the one place a rendered key
//! glyph is derived from the effective [`Keymap`], so the footer and the `?` help
//! overlay always advertise the key dispatch actually listens for (keybindings slice
//! 3). Slice 1 lowered a `keys { … }` block onto a [`Keymap`], slice 2 made it drive
//! [`translate_key`](crate::shell); here the *display* side reads the same table.
//!
//! The rule is uniform: **every character that names a pressable key is keymap-sourced**,
//! whether it sits in a [`Hint::Key`] cell or inside a `Bare`/`Note` label (the `/` in
//! `/ filter:` is `overview.filter` exactly as much as the `esc` beside it is
//! `overview.filter_clear`). What stays literal is *composition* — the `/` joiner, the
//! two-space gap in `k/↑  j/↓`, the ` or ` in the log scroll cell — and the labels.
//!
//! An action is named by an [`Action`] const from the block below (never a bare string at
//! a call site, so a typo is a compile error), and an action with **no** bound chord
//! renders **no hint at all** — a footer must never advertise an unpressable key. An action
//! that *is* bound but whose gate is closed for the current selection is a different case:
//! it renders **dim**, not absent ([`Keys::hint_gated`]), because the glyph exists and only
//! this instant's state withholds it.

use afkd_config::{KeyChord, KeyToken, Keymap, NamedKey, Scope};

use crate::legend::Hint;

/// One keymap action: its [`Scope`] plus the `&'static str` action name from the config
/// crate's `DEFAULT_KEYS` table. Call sites name actions only through the [`act`] consts.
pub type Action = (Scope, &'static str);

/// The action vocabulary the render surfaces name, a 1:1 mirror of the config crate's
/// `DEFAULT_KEYS` table (51 rows). Naming an action through a const rather than a string
/// literal makes a typo a compile error, and [`act::ALL`] lets a unit test assert every
/// referenced action is really bound in [`Keymap::default`] — an unknown pair would
/// silently render no hint at all.
pub(crate) mod act {
    use super::Action;
    use afkd_config::Scope;

    /// Quit the dashboard (`q`).
    pub(crate) const QUIT: Action = (Scope::Global, "quit");
    /// Reload the config (`Ctrl+R`).
    pub(crate) const RELOAD: Action = (Scope::Global, "reload");
    /// Toggle the `?` help overlay.
    pub(crate) const HELP: Action = (Scope::Global, "help");

    /// Start the selected service.
    pub(crate) const LIST_START: Action = (Scope::Overview, "service_start");
    /// Stop the selected service (and, twice, force-stop it).
    pub(crate) const LIST_STOP: Action = (Scope::Overview, "service_stop");
    /// Run the selected idle service now.
    pub(crate) const LIST_RUN: Action = (Scope::Overview, "service_run");
    /// Restart the selected service.
    pub(crate) const LIST_RESTART: Action = (Scope::Overview, "service_restart");
    /// Peek the selected service's activity (and toggle a group).
    pub(crate) const LIST_PEEK: Action = (Scope::Overview, "service_peek");
    /// Open the run (output) view.
    pub(crate) const LIST_OUTPUT: Action = (Scope::Overview, "show_output");
    /// Open the info view.
    pub(crate) const LIST_INFO: Action = (Scope::Overview, "show_info");
    /// Collapse the selected group.
    pub(crate) const LIST_GROUP_COLLAPSE: Action = (Scope::Overview, "group_collapse");
    /// Expand the selected group.
    pub(crate) const LIST_GROUP_EXPAND: Action = (Scope::Overview, "group_expand");
    /// Collapse every group.
    pub(crate) const LIST_COLLAPSE_ALL: Action = (Scope::Overview, "group_collapse_all");
    /// Expand every group.
    pub(crate) const LIST_EXPAND_ALL: Action = (Scope::Overview, "group_expand_all");
    /// Flip the overview between the flat, fully-qualified list and the grouped tree.
    pub(crate) const LIST_VIEW: Action = (Scope::Overview, "view");
    /// Move the list selection up.
    pub(crate) const LIST_UP: Action = (Scope::Overview, "up");
    /// Move the list selection down.
    pub(crate) const LIST_DOWN: Action = (Scope::Overview, "down");
    /// Jump to the first row.
    pub(crate) const LIST_FIRST: Action = (Scope::Overview, "first");
    /// Jump to the last row.
    pub(crate) const LIST_LAST: Action = (Scope::Overview, "last");
    /// Begin filter typing.
    pub(crate) const LIST_FILTER: Action = (Scope::Overview, "filter");
    /// Clear an active filter.
    pub(crate) const LIST_FILTER_CLEAR: Action = (Scope::Overview, "filter_clear");
    /// Lens the overview to the services that are working or crashed.
    pub(crate) const LIST_FILTER_BUSY: Action = (Scope::Overview, "filter_busy");
    /// Widen the selected service's queue lane by one.
    pub(crate) const LIST_QUEUE_WIDEN: Action = (Scope::Overview, "queue_widen");
    /// Narrow the selected service's queue lane by one.
    pub(crate) const LIST_QUEUE_NARROW: Action = (Scope::Overview, "queue_narrow");

    /// Narrow the lane under the cursor by one, from its own `Queues` row.
    pub(crate) const QUEUE_ROW_NARROW: Action = (Scope::Queues, "narrow");
    /// Widen the lane under the cursor by one, from its own `Queues` row.
    pub(crate) const QUEUE_ROW_WIDEN: Action = (Scope::Queues, "widen");

    /// Swap which of the run view's panes is shown.
    pub(crate) const RUN_FOCUS_NEXT: Action = (Scope::Output, "focus_next");
    /// Scope the log to the tree cursor's node / back to all.
    pub(crate) const RUN_SCOPE: Action = (Scope::Output, "scope");
    /// Leave the run view.
    pub(crate) const RUN_BACK: Action = (Scope::Output, "back");

    /// Move the tree cursor up.
    pub(crate) const TREE_UP: Action = (Scope::OutputTree, "up");
    /// Move the tree cursor down.
    pub(crate) const TREE_DOWN: Action = (Scope::OutputTree, "down");
    /// Toggle the tree node under the cursor.
    pub(crate) const TREE_TOGGLE: Action = (Scope::OutputTree, "toggle");
    /// Collapse the tree node / step to its parent.
    pub(crate) const TREE_COLLAPSE: Action = (Scope::OutputTree, "collapse");
    /// Expand the tree node / step to its child.
    pub(crate) const TREE_EXPAND: Action = (Scope::OutputTree, "expand");
    /// Jump to the top of the tree.
    pub(crate) const TREE_FIRST: Action = (Scope::OutputTree, "first");
    /// Toggle tree follow.
    pub(crate) const TREE_FOLLOW: Action = (Scope::OutputTree, "follow");
    /// Jump to the tree's live frontier.
    pub(crate) const TREE_FRONTIER: Action = (Scope::OutputTree, "follow_frontier");
    /// Expand every tree node.
    pub(crate) const TREE_EXPAND_ALL: Action = (Scope::OutputTree, "expand_all");
    /// Collapse every tree node.
    pub(crate) const TREE_COLLAPSE_ALL: Action = (Scope::OutputTree, "collapse_all");

    /// Scroll the log one line up.
    pub(crate) const LOG_UP: Action = (Scope::OutputLog, "up");
    /// Scroll the log one line down.
    pub(crate) const LOG_DOWN: Action = (Scope::OutputLog, "down");
    /// Scroll the log a half page up.
    pub(crate) const LOG_HALF_UP: Action = (Scope::OutputLog, "half_up");
    /// Scroll the log a half page down.
    pub(crate) const LOG_HALF_DOWN: Action = (Scope::OutputLog, "half_down");
    /// Page the log up.
    pub(crate) const LOG_PAGE_UP: Action = (Scope::OutputLog, "page_up");
    /// Page the log down.
    pub(crate) const LOG_PAGE_DOWN: Action = (Scope::OutputLog, "page_down");
    /// Jump to the top of the log.
    pub(crate) const LOG_TOP: Action = (Scope::OutputLog, "top");
    /// Jump to the bottom of the log.
    pub(crate) const LOG_BOTTOM: Action = (Scope::OutputLog, "bottom");
    /// Toggle log follow.
    pub(crate) const LOG_FOLLOW: Action = (Scope::OutputLog, "follow");

    /// Leave the info view.
    pub(crate) const INFO_BACK: Action = (Scope::Info, "back");

    /// Accept the confirm modal.
    pub(crate) const CONFIRM_ACCEPT: Action = (Scope::Confirm, "accept");
    /// Cancel the confirm modal.
    pub(crate) const CONFIRM_CANCEL: Action = (Scope::Confirm, "cancel");

    /// Every action the render surfaces name — the smell guard's input (an action absent
    /// from the config table binds nothing, so it would silently render no hint) and the
    /// total-rebind parity fixture's source. Test-only: production reaches each action
    /// through its own const.
    #[cfg(test)]
    pub(crate) const ALL: &[Action] = &[
        QUIT,
        RELOAD,
        HELP,
        LIST_START,
        LIST_STOP,
        LIST_RUN,
        LIST_RESTART,
        LIST_PEEK,
        LIST_OUTPUT,
        LIST_INFO,
        LIST_GROUP_COLLAPSE,
        LIST_GROUP_EXPAND,
        LIST_COLLAPSE_ALL,
        LIST_EXPAND_ALL,
        LIST_VIEW,
        LIST_UP,
        LIST_DOWN,
        LIST_FIRST,
        LIST_LAST,
        LIST_FILTER,
        LIST_FILTER_CLEAR,
        LIST_FILTER_BUSY,
        LIST_QUEUE_WIDEN,
        LIST_QUEUE_NARROW,
        QUEUE_ROW_NARROW,
        QUEUE_ROW_WIDEN,
        RUN_FOCUS_NEXT,
        RUN_SCOPE,
        RUN_BACK,
        TREE_UP,
        TREE_DOWN,
        TREE_TOGGLE,
        TREE_COLLAPSE,
        TREE_EXPAND,
        TREE_FIRST,
        TREE_FOLLOW,
        TREE_FRONTIER,
        TREE_EXPAND_ALL,
        TREE_COLLAPSE_ALL,
        LOG_UP,
        LOG_DOWN,
        LOG_HALF_UP,
        LOG_HALF_DOWN,
        LOG_PAGE_UP,
        LOG_PAGE_DOWN,
        LOG_TOP,
        LOG_BOTTOM,
        LOG_FOLLOW,
        INFO_BACK,
        CONFIRM_ACCEPT,
        CONFIRM_CANCEL,
    ];
}

/// The canonical display glyph for one chord — the single source of the key-glyph
/// vocabulary the help overlay's dialog convention (ADR-0032's amendment) fixes: named
/// keys spelled out and Title-cased, arrows as arrows, `Ctrl+<X>` with the letter
/// uppercased, and a printable char verbatim (its case is semantic — `g` and `G` are two
/// keys). `legend::assert_canonical_key_glyphs` polices the resulting cells.
///
/// Uppercasing a chord's letter is **lossless**, not merely conventional: the binding
/// grammar admits only the lowercase spelling ([`ConfigError::KeyCtrlUppercase`] refuses
/// `ctrl-U`), so `Ctrl+R` can only ever have come from `ctrl-r`.
///
/// [`ConfigError::KeyCtrlUppercase`]: afkd_config::ConfigError::KeyCtrlUppercase
fn glyph(chord: KeyChord) -> String {
    let key = match chord.key {
        KeyToken::Named(named) => named_glyph(named).to_string(),
        // A `ctrl-` chord names its letter uppercase (`Ctrl+R`); a bare char keeps its case.
        KeyToken::Char(c) if chord.ctrl => c.to_ascii_uppercase().to_string(),
        KeyToken::Char(c) => c.to_string(),
    };
    if chord.ctrl {
        format!("Ctrl+{key}")
    } else {
        key
    }
}

/// The Title-case / arrow spelling of a named key.
fn named_glyph(named: NamedKey) -> &'static str {
    match named {
        NamedKey::Up => "↑",
        NamedKey::Down => "↓",
        NamedKey::Left => "←",
        NamedKey::Right => "→",
        NamedKey::Enter => "Enter",
        NamedKey::Space => "Space",
        NamedKey::Esc => "Esc",
        NamedKey::Tab => "Tab",
        NamedKey::PageUp => "PgUp",
        NamedKey::PageDown => "PgDn",
        NamedKey::Backspace => "Backspace",
    }
}

/// The actions the input side **refuses while the daemon is draining** — the display half
/// of `top_command`'s blanket quitting refusal (`crates/app/src/top.rs`), which turns away
/// every operator verb plus the global reload. One table, consulted by both sides through
/// [`refused_while_quitting`] (dispatch reaches it via `crate::shell::quitting_refuses`), so
/// a footer can never advertise a key the drain would swallow, nor hide one that still works.
pub(crate) const REFUSED_WHILE_QUITTING: &[Action] = &[
    act::LIST_START,
    act::LIST_STOP,
    act::LIST_RUN,
    act::LIST_RESTART,
    act::LIST_QUEUE_WIDEN,
    act::LIST_QUEUE_NARROW,
    act::QUEUE_ROW_NARROW,
    act::QUEUE_ROW_WIDEN,
    act::RELOAD,
];

/// Whether `action` is one the drain refuses — see [`REFUSED_WHILE_QUITTING`].
pub(crate) fn refused_while_quitting(action: Action) -> bool {
    REFUSED_WHILE_QUITTING.contains(&action)
}

/// A cheap, `Copy` display view over the effective [`Keymap`]: the composers every footer
/// and help legend builds its key cells from. Held by reference — the shell builds one per
/// frame from its own keymap and hands it to the pure view builders, exactly as it hands
/// them `now` and the viewport.
///
/// It also carries the frame's `quitting` bit ([`quitting`](Self::quitting)): while a drain
/// is in flight a [`REFUSED_WHILE_QUITTING`] action reads as **unbound**, so every composer
/// below drops its row by the existing "no chord ⇒ no hint" rule. That is deliberately the
/// only place the suppression lives — no call site filters, so no future hint can forget to.
#[derive(Clone, Copy, Debug)]
pub struct Keys<'a> {
    map: &'a Keymap,
    quitting: bool,
}

impl<'a> From<&'a Keymap> for Keys<'a> {
    fn from(keymap: &'a Keymap) -> Self {
        Keys {
            map: keymap,
            quitting: false,
        }
    }
}

impl Keys<'_> {
    /// This frame's drain bit: with `yes`, the actions the input side refuses while quitting
    /// render no hint at all. The shell sets it from `model.is_quitting()` per frame.
    pub fn quitting(self, yes: bool) -> Self {
        Keys {
            quitting: yes,
            ..self
        }
    }

    /// `action`'s bound chords — **empty** when the drain refuses it, which is what makes a
    /// refused action indistinguishable from an unbound one to every composer below.
    fn chords(&self, action: Action) -> &[KeyChord] {
        if self.quitting && refused_while_quitting(action) {
            return &[];
        }
        self.map.chords(action.0, action.1)
    }

    /// The display glyph for `action`'s **first** chord, or `None` when it is unbound. The
    /// display convention for a multi-bound action: one glyph per action (`q`, not
    /// `q/Ctrl+C` — the alias is an escape hatch, not an advertisement).
    pub(crate) fn primary(&self, action: Action) -> Option<String> {
        self.chords(action).first().copied().map(glyph)
    }

    /// Every chord bound to `action`, `/`-joined (`Enter/Space`, `h/←`) — the cells that
    /// deliberately teach both spellings. `None` when the action is unbound.
    pub(crate) fn all(&self, action: Action) -> Option<String> {
        let chords = self.chords(action);
        if chords.is_empty() {
            return None;
        }
        Some(
            chords
                .iter()
                .copied()
                .map(glyph)
                .collect::<Vec<_>>()
                .join("/"),
        )
    }

    /// Two actions paired into one cell as `a/b` (`g/G`, `Ctrl+U/D`) — the footer's compact
    /// "these two keys do the opposite thing" shape. A `Ctrl+` prefix shared by both is
    /// elided on the second glyph (`Ctrl+U/D`, not `Ctrl+U/Ctrl+D`). `None` when **either**
    /// action is unbound: half a pair would advertise an unpressable key.
    pub(crate) fn pair(&self, first: Action, second: Action) -> Option<String> {
        let (a, b) = (self.primary(first)?, self.primary(second)?);
        let b = match (a.strip_prefix("Ctrl+"), b.strip_prefix("Ctrl+")) {
            (Some(_), Some(rest)) => rest.to_string(),
            _ => b,
        };
        Some(format!("{a}/{b}"))
    }

    /// The glyphs of `action`'s chords **after** the first, concatenated — the alternative
    /// spellings the log scroll cell tacks on (`k/j or ↑↓`). Empty when the action has one
    /// chord or none.
    pub(crate) fn alts(&self, action: Action) -> String {
        self.chords(action)
            .iter()
            .skip(1)
            .copied()
            .map(glyph)
            .collect()
    }

    /// [`primary`](Self::primary) wrapped in a [`Hint::Key`] with `label` — the shape a
    /// footer call site uses. `None` (an unbound action) means the caller omits the hint.
    pub(crate) fn hint(&self, action: Action, label: impl Into<String>) -> Option<Hint> {
        self.primary(action).map(|keys| Hint::key(keys, label))
    }

    /// [`hint`](Self::hint) for a **state-gated** cell: the hint is composed either way, and
    /// `live` only picks the weight the shell paints it at. The two "not now" cases are
    /// deliberately different — an **unbound** action still yields `None` (there is no glyph
    /// to print), while a bound key the selection cannot take *right now* yields a dim cell
    /// that holds its slot, so the footer's shape stops tracking the badge. Every
    /// state-gated call site goes through here, so no call site hand-builds a dim hint.
    pub(crate) fn hint_gated(
        &self,
        action: Action,
        label: impl Into<String>,
        live: bool,
    ) -> Option<Hint> {
        self.primary(action).map(|keys| {
            if live {
                Hint::key(keys, label)
            } else {
                Hint::dim_key(keys, label)
            }
        })
    }

    /// [`all`](Self::all) wrapped in a [`Hint::Key`] with `label`.
    pub(crate) fn hint_all(&self, action: Action, label: impl Into<String>) -> Option<Hint> {
        self.all(action).map(|keys| Hint::key(keys, label))
    }

    /// [`pair`](Self::pair) wrapped in a [`Hint::Key`] with `label`.
    pub(crate) fn hint_pair(
        &self,
        first: Action,
        second: Action,
        label: impl Into<String>,
    ) -> Option<Hint> {
        self.pair(first, second).map(|keys| Hint::key(keys, label))
    }

    /// A two-column movement cell — `all(up)`, two spaces, `all(down)` (`k/↑  j/↓`) — the
    /// help overlay's one non-join composition. `None` when either half is unbound.
    pub(crate) fn hint_move(
        &self,
        up: Action,
        down: Action,
        label: impl Into<String>,
    ) -> Option<Hint> {
        let (up, down) = (self.all(up)?, self.all(down)?);
        Some(Hint::key(format!("{up}  {down}"), label))
    }
}

#[cfg(test)]
pub(crate) mod testkit {
    //! Shared keymap fixtures for the footer/help ↔ keymap parity tests. One definition,
    //! reachable from every surface's test module (`layout`, `treeview`, `logview`,
    //! `infoview`, `help`, `shell`) — the pattern `crates/app/src/parity.rs` established.

    use std::sync::OnceLock;

    use super::{act, Keys};
    use crate::legend::Hint;
    use afkd_config::Keymap;

    /// The characters [`total_rebind`] draws its unique bindings from: `a-z` minus `o`/`r`,
    /// plus `A-Z`, plus the ten digits (60 for 51 actions — headroom on purpose, so the next
    /// action added does not re-open the choice). `o` and `r` are excluded so the ` or ` a
    /// *composed* cell contributes can never be mistaken for a bound key, and `/`/space are
    /// excluded because they are the composition characters themselves. The digits are safe on
    /// both counts: neither the ` or ` sweep nor the composition characters spell one, and no
    /// digit can reach a [`Hint::Key`] cell except through a bound chord — the whole glyph
    /// vocabulary ([`super::named_glyph`], `Ctrl+<letter>`, a printable char) is digit-free.
    /// A digit is a chord exactly as a letter is (`service_start [ "0" ]` loads), which is
    /// what the `{action} [ "{key}" ]` line [`total_rebind_source`] emits requires.
    pub(crate) const POOL: &str = "abcdefghijklmnpqstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

    /// Build a lowered keymap from a client file holding `src` — the seam the rebind tests
    /// drive display (and, in `shell`, dispatch) through. `src` is written as a `top.afkd`
    /// and read through [`afkd_config::load_top`], exactly as `afkd top` reads one (lang-v2
    /// §17.2). A file with no `keys { }` block yields [`Keymap::default`].
    pub(crate) fn keymap_of(src: &str) -> Keymap {
        let dir = tempfile::TempDir::new().expect("tempdir for a top.afkd");
        let path = dir.path().join("top.afkd");
        std::fs::write(&path, src).expect("write top.afkd");
        afkd_config::load_top(&path, &|_| None)
            .unwrap_or_else(|findings| panic!("`{src}` should load: {findings:?}"))
            .keymap
    }

    /// The stock keymap as a `'static` [`Keys`] — what a surface test renders against when
    /// it asserts today's default glyphs.
    pub(crate) fn stock() -> Keys<'static> {
        static STOCK: OnceLock<Keymap> = OnceLock::new();
        Keys::from(STOCK.get_or_init(Keymap::default))
    }

    /// A keymap in which **every** action the render surfaces name is rebound to a unique
    /// single char from [`POOL`], so no default glyph survives anywhere. The parity guard
    /// below then reads any leftover default key character as a hardcoded literal.
    pub(crate) fn total_rebind() -> Keymap {
        keymap_of(&total_rebind_source())
    }

    /// The `keys { … }` source [`total_rebind`] loads: every [`act::ALL`] row bound to its
    /// own pool char, grouped into the client file's scope blocks.
    ///
    /// The skeleton below is **fixed**, so a new [`Scope`] needs a block *and* a `body(…)`
    /// argument here: without them its actions land in `per_scope` and are silently dropped,
    /// and the parity guards then fail on a surviving *default* glyph rather than on the
    /// omission. Growing [`act::ALL`] past [`POOL`]'s length is the other silent trap — it
    /// `panic!`s at the `pool.next()` below rather than failing an assertion.
    fn total_rebind_source() -> String {
        let mut pool = POOL.chars();
        let mut per_scope: Vec<(afkd_config::Scope, Vec<String>)> = Vec::new();
        for &(scope, action) in act::ALL {
            let key = pool
                .next()
                .unwrap_or_else(|| panic!("the {} action pool is exhausted", act::ALL.len()));
            match per_scope.iter_mut().find(|(s, _)| *s == scope) {
                Some((_, lines)) => lines.push(format!("{action} [ \"{key}\" ]")),
                None => per_scope.push((scope, vec![format!("{action} [ \"{key}\" ]")])),
            }
        }
        let body = |scope| -> String {
            per_scope
                .iter()
                .find(|(s, _)| *s == scope)
                .map(|(_, lines)| lines.join("\n"))
                .unwrap_or_default()
        };
        format!(
            "keys {{\n\
             global {{\n{}\n}}\n\
             overview {{\n{}\n}}\n\
             queues {{\n{}\n}}\n\
             output {{\n{}\ntree {{\n{}\n}}\nlog {{\n{}\n}}\n}}\n\
             info {{\n{}\n}}\n\
             confirm {{\n{}\n}}\n\
             }}\n",
            body(afkd_config::Scope::Global),
            body(afkd_config::Scope::Overview),
            body(afkd_config::Scope::Queues),
            body(afkd_config::Scope::Output),
            body(afkd_config::Scope::OutputTree),
            body(afkd_config::Scope::OutputLog),
            body(afkd_config::Scope::Info),
            body(afkd_config::Scope::Confirm),
        )
    }

    /// The footer/help ↔ keymap parity guard: rendered against [`total_rebind`], no glyph
    /// in `hints` may still be a default key. The two arms differ **on purpose**, and the
    /// split is the guard's known limit:
    ///
    /// - [`Hint::Key`] is checked **structurally**: strip the composition characters
    ///   (` or `, `/`, spaces) and every remaining char must come from [`POOL`], so *any*
    ///   surviving literal — in any cell, present or future — fails.
    /// - [`Hint::Bare`] / [`Hint::Note`] labels are free prose (a drain count, a user's
    ///   filter needle, a selected service's name, "Stale (new config…)"), so a char sweep
    ///   is unwritable. Instead the two known prose-embedded default glyphs — the `(esc)`
    ///   affordance and the filter prompt's `/` — are asserted gone. **A new prose-embedded
    ///   key needs a new pattern here.**
    pub(crate) fn assert_no_literal_key_survives(hints: &[Hint]) {
        for hint in hints {
            match hint {
                Hint::Key { keys, .. } => {
                    let bare = keys.replace(" or ", "").replace(['/', ' '], "");
                    for ch in bare.chars() {
                        assert!(
                            POOL.contains(ch),
                            "key cell {keys:?} still shows the hardcoded glyph {ch:?}; every \
                             key character must come from the keymap"
                        );
                    }
                }
                Hint::Bare(label) | Hint::Note { label, .. } => {
                    for pattern in ["(esc)", "/ filter:", " · /"] {
                        assert!(
                            !label.contains(pattern),
                            "prose {label:?} still embeds the hardcoded key {pattern:?}"
                        );
                    }
                }
                // A category seam carries no text at all, so it can hide no glyph.
                Hint::Break => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::{keymap_of, stock, total_rebind, POOL};
    use super::*;

    /// Every glyph in the chord vocabulary: named keys Title-cased, arrows as arrows,
    /// `ctrl-` chords with an uppercased letter, and a printable char verbatim (case is
    /// semantic).
    #[test]
    fn glyph_renders_the_whole_chord_vocabulary() {
        let named = |n| {
            glyph(KeyChord {
                ctrl: false,
                key: KeyToken::Named(n),
            })
        };
        assert_eq!(named(NamedKey::Up), "↑");
        assert_eq!(named(NamedKey::Down), "↓");
        assert_eq!(named(NamedKey::Left), "←");
        assert_eq!(named(NamedKey::Right), "→");
        assert_eq!(named(NamedKey::Enter), "Enter");
        assert_eq!(named(NamedKey::Space), "Space");
        assert_eq!(named(NamedKey::Esc), "Esc");
        assert_eq!(named(NamedKey::Tab), "Tab");
        assert_eq!(named(NamedKey::PageUp), "PgUp");
        assert_eq!(named(NamedKey::PageDown), "PgDn");
        assert_eq!(named(NamedKey::Backspace), "Backspace");
        let ch = |ctrl, c| {
            glyph(KeyChord {
                ctrl,
                key: KeyToken::Char(c),
            })
        };
        assert_eq!(ch(false, 'g'), "g");
        assert_eq!(ch(false, 'G'), "G");
        assert_eq!(ch(false, '?'), "?");
        assert_eq!(ch(false, '/'), "/");
        assert_eq!(ch(true, 'r'), "Ctrl+R");
        assert_eq!(ch(true, 'u'), "Ctrl+U");
        // A `ctrl-` chord on a named key keeps the key's Title-case spelling.
        assert_eq!(
            glyph(KeyChord {
                ctrl: true,
                key: KeyToken::Named(NamedKey::Enter)
            }),
            "Ctrl+Enter"
        );
    }

    /// The composers over the stock keymap reproduce today's cells: one glyph for a
    /// multi-bound action, every glyph when the cell teaches both, and the paired shapes
    /// (including `Ctrl+U/D`'s elided second prefix).
    #[test]
    fn composers_reproduce_the_default_cells() {
        let keys = stock();
        assert_eq!(keys.primary(act::QUIT).as_deref(), Some("q"));
        assert_eq!(keys.primary(act::RELOAD).as_deref(), Some("Ctrl+R"));
        assert_eq!(keys.primary(act::LIST_PEEK).as_deref(), Some("Enter"));
        assert_eq!(keys.all(act::LIST_PEEK).as_deref(), Some("Enter/Space"));
        assert_eq!(keys.all(act::LIST_UP).as_deref(), Some("k/↑"));
        assert_eq!(keys.all(act::RUN_BACK).as_deref(), Some("o/Esc"));
        assert_eq!(
            keys.pair(act::LIST_FIRST, act::LIST_LAST).as_deref(),
            Some("g/G")
        );
        assert_eq!(
            keys.pair(act::LOG_HALF_UP, act::LOG_HALF_DOWN).as_deref(),
            Some("Ctrl+U/D"),
            "a shared Ctrl+ prefix elides on the second glyph"
        );
        assert_eq!(
            keys.pair(act::LOG_PAGE_UP, act::LOG_PAGE_DOWN).as_deref(),
            Some("PgUp/PgDn")
        );
        assert_eq!(keys.alts(act::LOG_UP), "↑");
        assert_eq!(
            keys.alts(act::LIST_FIRST),
            "",
            "a single-chord action has no alts"
        );
        assert_eq!(
            keys.hint_move(act::LIST_UP, act::LIST_DOWN, "Move selection"),
            Some(Hint::key("k/↑  j/↓", "Move selection"))
        );
    }

    /// The `Ctrl+` elision is *shared-prefix* only: a pair whose halves differ in modifier
    /// keeps both spellings, so a rebind can never read as the wrong chord.
    #[test]
    fn pair_elides_only_a_shared_ctrl_prefix() {
        let keys = keymap_of("keys { output { log { half_up [ \"u\" ] } } }");
        let keys = Keys::from(&keys);
        assert_eq!(
            keys.pair(act::LOG_HALF_UP, act::LOG_HALF_DOWN).as_deref(),
            Some("u/Ctrl+D")
        );
    }

    /// An unbound action renders no hint at all (decision #4) — never a blank key cell, so
    /// a footer cannot advertise an unpressable key. `keys { global { quit } }` lowers to
    /// an empty chord list, which is reachable from a real config.
    #[test]
    fn an_unbound_action_renders_no_hint() {
        let keymap = keymap_of("keys { global { quit [ ] } }");
        let keys = Keys::from(&keymap);
        assert_eq!(keys.primary(act::QUIT), None);
        assert_eq!(keys.all(act::QUIT), None);
        assert_eq!(keys.alts(act::QUIT), "");
        assert_eq!(keys.hint(act::QUIT, "quit"), None);
        assert_eq!(keys.hint_all(act::QUIT, "quit"), None);
        // Unbound beats gated, both ways round: a state gate can dim a key that *exists*, but
        // it can never conjure a cell for a key that does not.
        assert_eq!(keys.hint_gated(act::QUIT, "quit", true), None);
        assert_eq!(keys.hint_gated(act::QUIT, "quit", false), None);
        // …and on a bound action the flag is exactly the weight, nothing else.
        assert_eq!(
            keys.hint_gated(act::HELP, "help", true),
            Some(Hint::key("?", "help"))
        );
        assert_eq!(
            keys.hint_gated(act::HELP, "help", false),
            Some(Hint::dim_key("?", "help"))
        );
        // Half a pair is no pair: the whole cell is dropped rather than half-advertised.
        assert_eq!(keys.pair(act::QUIT, act::HELP), None);
        assert_eq!(keys.pair(act::HELP, act::QUIT), None);
        assert_eq!(keys.hint_move(act::QUIT, act::HELP, "move"), None);
        // The rest of the keymap is untouched.
        assert_eq!(keys.primary(act::HELP).as_deref(), Some("?"));
    }

    /// Decision #5's smell guard: every action a render surface names is really bound in
    /// the stock keymap. An action name the config table does not know would bind nothing
    /// and silently render no hint — here it fails loudly instead.
    #[test]
    fn every_referenced_action_is_bound() {
        let keys = stock();
        for &action in act::ALL {
            assert!(
                keys.primary(action).is_some(),
                "{action:?} is named by a render surface but bound by no default keymap row"
            );
        }
    }

    /// The parity fixture really is total: each of the 51 actions holds exactly one chord,
    /// and every one of those chords is a distinct pool char (so a surviving default glyph
    /// anywhere is unambiguous).
    #[test]
    fn total_rebind_binds_every_action_to_a_unique_pool_char() {
        let keymap = total_rebind();
        let keys = Keys::from(&keymap);
        let mut seen: Vec<String> = Vec::new();
        for &action in act::ALL {
            let glyph = keys
                .primary(action)
                .unwrap_or_else(|| panic!("{action:?} is rebound"));
            assert_eq!(glyph.chars().count(), 1, "{action:?} → {glyph:?}");
            assert!(
                POOL.contains(&glyph),
                "{action:?} → {glyph:?} is outside the pool"
            );
            assert!(!seen.contains(&glyph), "{glyph:?} is bound twice");
            assert_eq!(keys.alts(action), "", "{action:?} keeps no default alias");
            seen.push(glyph);
        }
        assert_eq!(seen.len(), act::ALL.len());
    }

    /// The suppression seam itself: with the drain bit set, **exactly** the actions the input
    /// side refuses read as unbound, and every other action is untouched. Every composer is
    /// checked, not just `primary` — a refused action must vanish from a `/`-joined cell, a
    /// pair (which drops whole when either half is unbound), the alt list, and every `hint_*`
    /// wrapper alike, so no surface can leak a refused key through a shape nobody thought of.
    /// Stated over `act::ALL`, so a future action row has to be classified rather than
    /// silently defaulting to "still advertised".
    #[test]
    fn a_quitting_keys_reads_exactly_the_refused_actions_as_unbound() {
        let (live, drained) = (stock(), stock().quitting(true));
        for &action in act::ALL {
            let refused = refused_while_quitting(action);
            assert_eq!(
                drained.primary(action).is_none(),
                refused,
                "{action:?}: refused == unbound while quitting"
            );
            assert_eq!(drained.all(action).is_none(), refused, "{action:?} (all)");
            assert_eq!(
                drained.hint(action, "x").is_none(),
                refused,
                "{action:?} (hint)"
            );
            // The drain **removes** a refused cell; it does not dim it. The gated composer
            // is no exception — a key the drain has taken away has no glyph to print at all,
            // whichever way its state gate happens to fall this frame.
            for live in [true, false] {
                assert_eq!(
                    drained.hint_gated(action, "x", live).is_none(),
                    refused,
                    "{action:?} (hint_gated, live={live})"
                );
            }
            assert_eq!(
                drained.alts(action).is_empty(),
                refused || live.alts(action).is_empty(),
                "{action:?} (alts)"
            );
            // A pair with a refused half drops whole — half a pair would advertise a key the
            // drain has taken away.
            assert!(
                drained.pair(action, act::HELP).is_none() == refused,
                "{action:?} (pair)"
            );
            // Nothing is *added* by the drain, and a non-refused action is byte-identical.
            if !refused {
                assert_eq!(drained.primary(action), live.primary(action), "{action:?}");
                assert_eq!(drained.all(action), live.all(action), "{action:?}");
            }
        }
        // The four lane keys are in it because they *mutate the daemon* — a draining daemon
        // refuses the wire command outright — unlike the busy lens and `view`, which are pure
        // client-side toggles (named below). Both spellings of the lane verbs are listed: the
        // `+`/`-` pair a service row spends and the `h`/`l` pair a `Queues` row spends resolve
        // to the same two wire commands, so a drain must take away both or the footer would
        // advertise an `h` its own dispatch refuses.
        assert_eq!(
            REFUSED_WHILE_QUITTING,
            &[
                act::LIST_START,
                act::LIST_STOP,
                act::LIST_RUN,
                act::LIST_RESTART,
                act::LIST_QUEUE_WIDEN,
                act::LIST_QUEUE_NARROW,
                act::QUEUE_ROW_NARROW,
                act::QUEUE_ROW_WIDEN,
                act::RELOAD
            ]
        );
        // Without the bit the table is inert — the same `Keys` advertises all nine.
        assert!(REFUSED_WHILE_QUITTING
            .iter()
            .all(|&a| live.primary(a).is_some()));
        // Named explicitly because it is a decision, not an omission: the busy lens is a pure
        // view toggle like `view` — it never reaches the daemon, so `top_command`'s blanket
        // quitting refusal is not in play, and the drain must not swallow it. A lensed board
        // is exactly how an operator watches a drain finish.
        for kept in [act::LIST_FILTER_BUSY, act::LIST_VIEW] {
            assert!(!refused_while_quitting(kept), "{kept:?} survives the drain");
            assert_eq!(drained.hint(kept, "x"), live.hint(kept, "x"), "{kept:?}");
        }
    }
}

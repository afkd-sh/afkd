//! The dashboard's **colour vocabulary**: which hue every render surface reaches for,
//! and at which depth it is spelled.
//!
//! Two things live here and nowhere else. [`Palette`] is the *depth* — plain (the
//! `NO_COLOR` convention), the 16-colour ANSI default, or the 24-bit opt-in the
//! operator asks for with `top { color truecolor }`. [`Hue`] is the *role* — the ten
//! meanings [`docs/tui-style.md`](../../../docs/tui-style.md) §5 states in prose, one
//! role per meaning. [`shell`](crate::shell) picks a role; this module decides what
//! that role looks like, so the whole crate names a `Color::` literal in exactly one
//! file (a drift guard in `shell`'s tests holds that property).
//!
//! The two coloured arms differ **only** in hue: same glyphs, same `BOLD`/`DIM`
//! baseline, same widths. That is what makes `Ansi` byte-identical to the render that
//! predates this module, and what makes `Rgb` a table swap rather than a restyling.
//!
//! The `Rgb` arm assumes a **dark** terminal ground (`#0d1117`-class), which is why it
//! is opt-in and not the default: a light theme remaps a named ANSI colour, but it
//! cannot remap an RGB triple.

use std::ffi::OsStr;

use ratatui::style::Color;

/// The palette depth the shell paints from — the third state a `color: bool` could not
/// hold.
///
/// [`Palette::Plain`] is `NO_COLOR` (no hue at all), [`Palette::Ansi`] is the
/// 16-colour default, and [`Palette::Rgb`] is the 24-bit opt-in. The depth a shell
/// holds is always a **decided** one: there is deliberately no `Auto` variant, because
/// `auto` is resolved against the environment once, at the edge (see
/// [`from_setting`]), so nothing below that edge has to read the environment to know
/// what a hue means.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Palette {
    /// No colour at all: the `NO_COLOR` render, where the `BOLD`/`DIM` baseline alone
    /// carries every signal.
    Plain,
    /// The 16-colour ANSI palette — the default, and what afkd painted before the
    /// depth switch existed.
    #[default]
    Ansi,
    /// The 24-bit palette (`Color::Rgb`, SGR `38;2;r;g;b`), asked for by
    /// `top { color truecolor }`.
    Rgb,
}

/// A hue **role**: what a coloured cell *means*, independent of which triple spells it.
///
/// Ten roles is exactly the set of hues the dashboard picks between, so every
/// `Color::` decision in the shell is one of these words.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Hue {
    /// afkd's accent: `▶ Busy`, the one thing that shouts. Under [`Palette::Rgb`] this is
    /// the terminal blue `#2eb8f8` — the same blue the 🔹/🔷 row icons already carry as
    /// self-coloured emoji, which no palette can recolour and which is therefore what the
    /// TUI has to match.
    Accent,
    /// The pre-fire tier: `▷ Queued`/`◎ Checking`, the work that exists but is not running
    /// yet. Under [`Palette::Rgb`] it earns its **own** darker step of the accent; under
    /// [`Palette::Ansi`] it is deliberately the accent itself, because a 16-colour palette
    /// has no darker cyan to name — there the `DIM` baseline [`shell`](crate::shell)
    /// applies is the whole separation.
    AccentDim,
    /// A transition in flight: `◌ Starting`/`■ Stopping`, and a recovered `↻` node.
    Caution,
    /// A fault: `✕ Crashed`, and a failed/killed trace node.
    Alarm,
    /// Health: the header's running dot, and an `Ok` trace node.
    Ok,
    /// A live but unoccupied service: `● Idle`.
    Idle,
    /// De-emphasis: `□ Stopped`, a receded row or cell, an unavailable key hint, the
    /// quiet trace-node statuses.
    Muted,
    /// A structurally whitened cell: a live key hint, the selected tree label.
    Bright,
    /// The selected row's background bar. Used on the `bg` axis, never the `fg` one.
    Selection,
    /// The terminal's **own** foreground (`Color::Reset`) — the tree connector's
    /// deliberate non-choice. It is the same `Reset` in both coloured arms: pinning it
    /// to a triple is exactly the tint it was peeled off to escape.
    Inherit,
}

/// The selected list row's background bar (ADR-look experiment): a steel selection-blue
/// ([`Color::Indexed`] 24, `#005f87`-class — the fzf/lazygit idiom) painted under the whole
/// selected row so the eye lands on a filled block rather than hunting for "the brightest
/// row". A *hue* (not a gray) so the bar reads as "selection" against both pure black and a
/// themed-dark background (`#1e1e1e`/`#282828`) where the old `Indexed(237)` gray vanished.
/// Still chosen **darker in luminance than every status fg** (White/Green/Red/default) so each
/// per-cell **status** hue — the `✕ Crashed` alarm, the `▶ Busy` accent, a transitional
/// caution — stays legible on top; the bar carries selection, the fg keeps carrying status. The one tint
/// that does *not* ride the bar is the `Stopped` de-emphasis: `DarkGray` sinks into the blue, so
/// a selected stopped row lifts its recede entirely instead (`stopped_recede`). `row_style` also
/// lays `Modifier::BOLD` over the selected line as a **theme-independent** second cue, so
/// selection survives even where a terminal renders the bar faintly. Under `NO_COLOR` there is
/// no palette, so `row_style` falls back to `Modifier::REVERSED` instead (theme-adaptive). A
/// single const: trivially retunable, and the whole scheme is reversible by design. Its 24-bit
/// twin lives in [`rgb`], which records why that one is a shade darker.
pub(crate) const SELECTION_BG: Color = Color::Indexed(24);

/// The 16-colour spelling of each role: exactly the `Color::` literals the shell named
/// before the depth switch existed, which is what keeps this arm byte-identical.
const fn ansi(role: Hue) -> Color {
    match role {
        Hue::Accent => Color::Cyan,
        // The one spelling this arm hands to two roles, and the reason the pre-fire tier
        // exists as a role at all: there is no darker cyan among sixteen colours, so the
        // pre-fire cell keeps the accent and rides the `DIM` it was already given.
        Hue::AccentDim => Color::Cyan,
        Hue::Caution => Color::Yellow,
        Hue::Alarm => Color::Red,
        Hue::Ok => Color::Green,
        Hue::Idle => Color::Gray,
        Hue::Muted => Color::DarkGray,
        Hue::Bright => Color::White,
        Hue::Selection => SELECTION_BG,
        Hue::Inherit => Color::Reset,
    }
}

/// Every contrast figure in `docs/tui-style.md` §5 is measured against that ground.
///
/// The accent is this blue and not the terminal's cyan because the 🔹/🔷 row icons are
/// self-coloured emoji no palette can recolour — a constraint a stylesheet does not have. A
/// rename here has to be followed there.
///
/// The selection bar is a deliberate small darkening of `SELECTION_BG` (`#005f87` →
/// `#0d4a63`): every status fg it has to carry gains contrast on it — alarm 2.10 →
/// 2.88, accent 3.12 → 4.29, idle 3.58 → 4.91 — while the bar still reads as a band.
const fn rgb(role: Hue) -> Color {
    match role {
        Hue::Accent => Color::from_u32(0x002e_b8f8),
        // A darker step of the accent, not a hue of its own: the accent's own OKLCH hue (`h
        // 234.7`) at 0.78 of its chroma. 4.89 on the ground and 2.49 on the selection bar —
        // the weakest figure in the table, beside the alarm's 2.88, and accepted because the
        // `▷`/`◎` shapes and the `DIM` both survive the bar.
        Hue::AccentDim => Color::from_u32(0x0029_8ab9),
        Hue::Caution => Color::from_u32(0x00d2_9922),
        Hue::Alarm => Color::from_u32(0x00f8_5149),
        Hue::Ok => Color::from_u32(0x003f_b950),
        Hue::Idle => Color::from_u32(0x00b1_bac4),
        Hue::Muted => Color::from_u32(0x008b_949e),
        Hue::Bright => Color::from_u32(0x00f0_f6fc),
        Hue::Selection => Color::from_u32(0x000d_4a63),
        Hue::Inherit => Color::Reset,
    }
}

impl Palette {
    /// Whether any hue is emitted at all — the drop-in for the old `if color`.
    #[must_use]
    pub const fn on(self) -> bool {
        !matches!(self, Palette::Plain)
    }

    /// The colour this depth spells `role` in, or `None` under [`Palette::Plain`],
    /// where the caller keeps its `BOLD`/`DIM` baseline and lays no hue over it.
    pub(crate) const fn hue(self, role: Hue) -> Option<Color> {
        match self {
            Palette::Plain => None,
            _ => Some(self.always_hue(role)),
        }
    }

    /// The colour for `role` **ungated** by [`Palette::Plain`], which falls back to the
    /// 16-colour spelling rather than to no hue at all.
    ///
    /// One caller: the receded-cell mute (`shell::recede_style`), the single place afkd
    /// deliberately paints a hue under `NO_COLOR` too — off the selection bar the muted fg
    /// *is* the recede, and dropping it there would leave `DIM` alone on a surface where the
    /// selection has already spent `REVERSED`. Everything else goes through [`hue`](Self::hue).
    pub(crate) const fn always_hue(self, role: Hue) -> Color {
        match self {
            Palette::Plain | Palette::Ansi => ansi(role),
            Palette::Rgb => rgb(role),
        }
    }
}

/// Whether the terminal advertises 24-bit colour: `COLORTERM`, trimmed and compared
/// case-insensitively, is `truecolor` or `24bit`. A non-UTF-8 value simply does not
/// match.
///
/// Tolerant of case and surrounding whitespace because this value comes from an
/// external environment whose spelling afkd does not control — unlike the setting word
/// [`from_setting`] matches, which is afkd's own grammar and therefore exact.
fn truecolor_advertised(var: Option<&OsStr>) -> bool {
    var.is_some_and(|v| {
        let v = v.to_string_lossy();
        let v = v.trim();
        v.eq_ignore_ascii_case("truecolor") || v.eq_ignore_ascii_case("24bit")
    })
}

/// The palette a `top { color <word> }` asks for, with `auto` resolved against the
/// `COLORTERM` value handed in as data. `None` for an unrecognised word — the caller
/// stamps that as a config fault and falls back to [`Palette::Ansi`].
///
/// The word is matched **exactly**, as every other afkd config value word is; the
/// environment read is the caller's, so this stays a pure function.
#[must_use]
pub fn from_setting(word: &str, colorterm: Option<&OsStr>) -> Option<Palette> {
    match word {
        "ansi" => Some(Palette::Ansi),
        "truecolor" => Some(Palette::Rgb),
        "auto" => Some(if truecolor_advertised(colorterm) {
            Palette::Rgb
        } else {
            Palette::Ansi
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStrExt;

    use super::*;

    /// Every role resolves under both coloured arms and under none of `Plain`, so a new
    /// role cannot be added with only half a table (the `match`es are exhaustive, but
    /// this pins the `Plain` leg too).
    #[test]
    fn every_role_resolves_in_both_coloured_arms_and_in_neither_plain_one() {
        let roles = [
            Hue::Accent,
            Hue::AccentDim,
            Hue::Caution,
            Hue::Alarm,
            Hue::Ok,
            Hue::Idle,
            Hue::Muted,
            Hue::Bright,
            Hue::Selection,
            Hue::Inherit,
        ];
        for role in roles {
            assert_eq!(Palette::Plain.hue(role), None, "{role:?} under Plain");
            assert!(
                Palette::Ansi.hue(role).is_some(),
                "{role:?} has no ANSI spelling"
            );
            assert!(
                Palette::Rgb.hue(role).is_some(),
                "{role:?} has no RGB spelling"
            );
        }
    }

    /// The ANSI arm is the render that predates the switch: these are the literals the
    /// shell's own assertions still name.
    #[test]
    fn the_ansi_arm_spells_the_sixteen_colour_render_it_replaced() {
        assert_eq!(Palette::Ansi.hue(Hue::Accent), Some(Color::Cyan));
        // The pre-fire tier is the accent itself here — stated as the alias it is, so the
        // 16-colour render is provably unmoved by the role's arrival rather than
        // coincidentally equal to what it painted before.
        assert_eq!(Palette::Ansi.hue(Hue::AccentDim), Some(Color::Cyan));
        assert_eq!(
            Palette::Ansi.hue(Hue::AccentDim),
            Palette::Ansi.hue(Hue::Accent)
        );
        assert_eq!(Palette::Ansi.hue(Hue::Caution), Some(Color::Yellow));
        assert_eq!(Palette::Ansi.hue(Hue::Alarm), Some(Color::Red));
        assert_eq!(Palette::Ansi.hue(Hue::Ok), Some(Color::Green));
        assert_eq!(Palette::Ansi.hue(Hue::Idle), Some(Color::Gray));
        assert_eq!(Palette::Ansi.hue(Hue::Muted), Some(Color::DarkGray));
        assert_eq!(Palette::Ansi.hue(Hue::Bright), Some(Color::White));
        assert_eq!(Palette::Ansi.hue(Hue::Selection), Some(Color::Indexed(24)));
    }

    #[test]
    fn the_rgb_arm_spells_the_hexes_the_style_contract_quotes() {
        assert_eq!(
            Palette::Rgb.hue(Hue::Accent),
            Some(Color::Rgb(0x2e, 0xb8, 0xf8))
        );
        assert_eq!(
            Palette::Rgb.hue(Hue::AccentDim),
            Some(Color::Rgb(0x29, 0x8a, 0xb9))
        );
        assert_eq!(
            Palette::Rgb.hue(Hue::Caution),
            Some(Color::Rgb(0xd2, 0x99, 0x22))
        );
        assert_eq!(
            Palette::Rgb.hue(Hue::Alarm),
            Some(Color::Rgb(0xf8, 0x51, 0x49))
        );
        assert_eq!(
            Palette::Rgb.hue(Hue::Ok),
            Some(Color::Rgb(0x3f, 0xb9, 0x50))
        );
        assert_eq!(
            Palette::Rgb.hue(Hue::Idle),
            Some(Color::Rgb(0xb1, 0xba, 0xc4))
        );
        assert_eq!(
            Palette::Rgb.hue(Hue::Muted),
            Some(Color::Rgb(0x8b, 0x94, 0x9e))
        );
        assert_eq!(
            Palette::Rgb.hue(Hue::Bright),
            Some(Color::Rgb(0xf0, 0xf6, 0xfc))
        );
        assert_eq!(
            Palette::Rgb.hue(Hue::Selection),
            Some(Color::Rgb(0x0d, 0x4a, 0x63))
        );
    }

    /// `Inherit` is the terminal's own fg in **both** coloured arms: the connector's
    /// non-choice survives the depth switch untinted.
    #[test]
    fn inherit_stays_the_terminals_own_foreground_in_both_arms() {
        assert_eq!(Palette::Ansi.hue(Hue::Inherit), Some(Color::Reset));
        assert_eq!(Palette::Rgb.hue(Hue::Inherit), Some(Color::Reset));
    }

    /// No coloured arm reuses one triple for two roles: ten meanings, ten spellings — bar
    /// `Inherit`, the deliberate non-choice, and bar the one documented alias, `AccentDim`
    /// under `Ansi`, which has no darker cyan to name and is separated by the shell's `DIM`
    /// baseline instead. The alias is then asserted **positively** in both directions
    /// below, so it stays a pinned decision rather than a hole: an accidental future
    /// collision still fails here, and a change that split the alias fails there.
    #[test]
    fn no_two_roles_share_a_spelling_within_an_arm() {
        for depth in [Palette::Ansi, Palette::Rgb] {
            let hues = [
                Hue::Accent,
                Hue::AccentDim,
                Hue::Caution,
                Hue::Alarm,
                Hue::Ok,
                Hue::Idle,
                Hue::Muted,
                Hue::Bright,
                Hue::Selection,
            ]
            .map(|role| (role, depth.hue(role)));
            for (i, (ra, a)) in hues.iter().enumerate() {
                for (rb, b) in &hues[i + 1..] {
                    // The accent pair is the exemption, and only in the 16-colour arm.
                    let aliased = matches!(
                        (ra, rb),
                        (Hue::Accent, Hue::AccentDim) | (Hue::AccentDim, Hue::Accent)
                    ) && depth == Palette::Ansi;
                    if aliased {
                        continue;
                    }
                    assert_ne!(a, b, "{depth:?} spells {ra:?} and {rb:?} the same");
                }
            }
        }
        // The exemption, stated as the decision it is: one spelling at sixteen colours, two
        // at 24-bit — which is the whole of what this role buys.
        assert_eq!(
            Palette::Ansi.hue(Hue::AccentDim),
            Palette::Ansi.hue(Hue::Accent),
            "the 16-colour arm has no darker cyan, so the pre-fire tier keeps the accent"
        );
        assert_ne!(
            Palette::Rgb.hue(Hue::AccentDim),
            Palette::Rgb.hue(Hue::Accent),
            "at 24-bit the pre-fire tier owns its own step, not a modifier"
        );
    }

    /// The ungated resolution keeps the 16-colour spelling under `Plain`, so the one
    /// caller that paints a hue under `NO_COLOR` stays byte-identical, and still swaps to
    /// the 24-bit table under `Rgb`.
    #[test]
    fn always_hue_falls_back_to_the_ansi_spelling_under_plain() {
        assert_eq!(Palette::Plain.always_hue(Hue::Muted), Color::DarkGray);
        assert_eq!(Palette::Ansi.always_hue(Hue::Muted), Color::DarkGray);
        assert_eq!(
            Palette::Rgb.always_hue(Hue::Muted),
            Color::Rgb(0x8b, 0x94, 0x9e)
        );
        // And it agrees with `hue` wherever `hue` yields anything at all.
        for depth in [Palette::Ansi, Palette::Rgb] {
            assert_eq!(depth.hue(Hue::Muted), Some(depth.always_hue(Hue::Muted)));
        }
    }

    /// `on()` is exactly "not `Plain`" — the predicate every `if color` became.
    #[test]
    fn on_is_true_for_both_coloured_arms_only() {
        assert!(!Palette::Plain.on());
        assert!(Palette::Ansi.on());
        assert!(Palette::Rgb.on());
    }

    /// The default depth is the 16-colour render, so a config that never mentions the
    /// key paints exactly what it painted before.
    #[test]
    fn the_default_depth_is_ansi() {
        assert_eq!(Palette::default(), Palette::Ansi);
    }

    /// `auto` reads `COLORTERM`, tolerating case and surrounding whitespace; anything
    /// that is not a truecolor advertisement stays on the 16-colour arm.
    #[test]
    fn from_setting_resolves_auto_against_colorterm() {
        let advertises = ["truecolor", "24bit", "TrueColor", "  truecolor  ", "24BIT"];
        for var in advertises {
            assert_eq!(
                from_setting("auto", Some(OsStr::new(var))),
                Some(Palette::Rgb),
                "COLORTERM={var:?} advertises 24-bit colour"
            );
        }
        let quiet = ["", "   ", "256color", "xterm-256color", "truecolour", "24"];
        for var in quiet {
            assert_eq!(
                from_setting("auto", Some(OsStr::new(var))),
                Some(Palette::Ansi),
                "COLORTERM={var:?} does not advertise 24-bit colour"
            );
        }
        assert_eq!(from_setting("auto", None), Some(Palette::Ansi));

        // A non-UTF-8 value is lossily read and simply does not match.
        let mangled = OsStr::from_bytes(b"true\xffcolor");
        assert_eq!(from_setting("auto", Some(mangled)), Some(Palette::Ansi));
    }

    /// The two explicit words ignore the environment entirely — `auto` is the only
    /// value that consults it.
    #[test]
    fn the_explicit_words_ignore_colorterm() {
        for var in [None, Some(OsStr::new("truecolor")), Some(OsStr::new(""))] {
            assert_eq!(from_setting("ansi", var), Some(Palette::Ansi));
            assert_eq!(from_setting("truecolor", var), Some(Palette::Rgb));
        }
    }

    /// The setting word is afkd's own grammar: matched exactly, no case folding and no
    /// trimming, so a misspelling is a stamped fault rather than a silent guess.
    #[test]
    fn from_setting_rejects_anything_but_the_three_words() {
        for word in [
            "",
            " ",
            "Truecolor",
            "TRUECOLOR",
            "truecolour",
            " truecolor",
            "truecolor ",
            "ANSI",
            "Auto",
            "rgb",
            "256color",
            "yes",
        ] {
            assert_eq!(
                from_setting(word, Some(OsStr::new("truecolor"))),
                None,
                "{word:?} is not a colour depth"
            );
        }
    }
}

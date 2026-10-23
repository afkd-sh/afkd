//! The dashboard's colour vocabulary: [`Palette`] is the depth (plain, 16-colour ANSI, or
//! 24-bit), and [`Hue`] the role a coloured cell plays. The shell picks a role and this
//! module spells it, so the crate names a `Color::` literal in this one file. The `Rgb` arm
//! assumes a dark ground, which is why it is opt-in: a light theme can remap a named ANSI
//! colour but not an RGB triple.

use std::ffi::OsStr;

use ratatui::style::Color;

/// The palette depth the shell paints from. There is no `Auto` variant: `auto` is resolved
/// against the environment once, in [`from_setting`], so nothing below reads it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Palette {
    /// No colour at all: the `NO_COLOR` render, where `BOLD`/`DIM` carry every signal.
    Plain,
    /// The 16-colour ANSI palette, the default.
    #[default]
    Ansi,
    /// The 24-bit palette, asked for by `top { color truecolor }`.
    Rgb,
}

/// A hue role: what a coloured cell means, independent of which triple spells it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Hue {
    /// afkd's accent: `▶ Busy`. Under [`Palette::Rgb`] it is the blue of the 🔹/🔷 row
    /// icons, self-coloured emoji that no palette can recolour.
    Accent,
    /// The pre-run tier: `▷ Queued`/`◎ Checking`. Under [`Palette::Ansi`] it is the accent
    /// itself, since sixteen colours have no darker cyan; the `DIM` baseline separates them.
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
    /// The terminal's own foreground (`Color::Reset`), the tree connector's deliberate
    /// non-choice; pinning it to a triple is the tint it was peeled off to escape.
    Inherit,
}

/// The selected row's background bar: a steel blue, a hue rather than a gray so it reads on
/// both pure black and themed-dark grounds, and darker than every status fg so each stays
/// legible on it. `Stopped`'s `DarkGray` sinks into it, so a selected stopped row drops its
/// recede instead.
pub(crate) const SELECTION_BG: Color = Color::Indexed(24);

/// The 16-colour spelling of each role.
const fn ansi(role: Hue) -> Color {
    match role {
        Hue::Accent => Color::Cyan,
        // No darker cyan among sixteen colours, so the pre-run tier keeps the accent and
        // rides its `DIM`.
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

/// The 24-bit spelling of each role, tuned on a dark ground (`#0d1117`). The selection bar
/// is a shade darker than `SELECTION_BG`, so every status fg on it gains contrast.
const fn rgb(role: Hue) -> Color {
    match role {
        Hue::Accent => Color::from_u32(0x002e_b8f8),
        // The accent's own OKLCH hue at 0.78 of its chroma: the weakest contrast on the
        // selection bar, accepted because the `▷`/`◎` shapes and the `DIM` survive it.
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
    /// Whether any hue is emitted at all.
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

    /// The colour for `role` even under [`Palette::Plain`], where it falls back to the
    /// 16-colour spelling. Only for the receded-cell mute: off the selection bar the muted fg
    /// is the recede, and `REVERSED` is already spent on the selection.
    pub(crate) const fn always_hue(self, role: Hue) -> Color {
        match self {
            Palette::Plain | Palette::Ansi => ansi(role),
            Palette::Rgb => rgb(role),
        }
    }
}

/// Whether `COLORTERM`, trimmed and case-folded, is `truecolor` or `24bit`. Tolerant because
/// the environment's spelling is not afkd's, unlike the exact setting word.
fn truecolor_advertised(var: Option<&OsStr>) -> bool {
    var.is_some_and(|v| {
        let v = v.to_string_lossy();
        let v = v.trim();
        v.eq_ignore_ascii_case("truecolor") || v.eq_ignore_ascii_case("24bit")
    })
}

/// The palette a `top { color <word> }` asks for, `auto` resolved against `colorterm`.
/// `None` for an unrecognised word; the caller faults it and falls back to
/// [`Palette::Ansi`].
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

    /// Every role's spelling on every arm: the ANSI column is the 16-colour render that
    /// predates the switch, the RGB column the hexes `docs/tui-style.md` §5 quotes, and
    /// `Plain` spells nothing — except through `always_hue`, which falls back to ANSI so the
    /// one caller painting under `NO_COLOR` stays byte-identical.
    #[test]
    fn every_role_spells_its_contract_colour_on_every_arm() {
        let roles = [
            (Hue::Accent, Color::Cyan, Color::Rgb(0x2e, 0xb8, 0xf8)),
            // The pre-run tier aliases the accent at sixteen colours (no darker cyan).
            (Hue::AccentDim, Color::Cyan, Color::Rgb(0x29, 0x8a, 0xb9)),
            (Hue::Caution, Color::Yellow, Color::Rgb(0xd2, 0x99, 0x22)),
            (Hue::Alarm, Color::Red, Color::Rgb(0xf8, 0x51, 0x49)),
            (Hue::Ok, Color::Green, Color::Rgb(0x3f, 0xb9, 0x50)),
            (Hue::Idle, Color::Gray, Color::Rgb(0xb1, 0xba, 0xc4)),
            (Hue::Muted, Color::DarkGray, Color::Rgb(0x8b, 0x94, 0x9e)),
            (Hue::Bright, Color::White, Color::Rgb(0xf0, 0xf6, 0xfc)),
            (
                Hue::Selection,
                Color::Indexed(24),
                Color::Rgb(0x0d, 0x4a, 0x63),
            ),
            // The connector's non-choice: the terminal's own fg in both coloured arms.
            (Hue::Inherit, Color::Reset, Color::Reset),
        ];
        for (role, ansi, rgb) in roles {
            assert_eq!(Palette::Plain.hue(role), None, "{role:?} under Plain");
            assert_eq!(Palette::Ansi.hue(role), Some(ansi), "{role:?} under Ansi");
            assert_eq!(Palette::Rgb.hue(role), Some(rgb), "{role:?} under Rgb");
            assert_eq!(
                Palette::Plain.always_hue(role),
                ansi,
                "{role:?} always, Plain"
            );
            assert_eq!(
                Palette::Ansi.always_hue(role),
                ansi,
                "{role:?} always, Ansi"
            );
            assert_eq!(Palette::Rgb.always_hue(role), rgb, "{role:?} always, Rgb");
        }
        // `on()` is exactly "not `Plain`" — the predicate every `if color` became.
        assert_eq!(
            [Palette::Plain, Palette::Ansi, Palette::Rgb].map(Palette::on),
            [false, true, true]
        );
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
            "the 16-colour arm has no darker cyan, so the pre-run tier keeps the accent"
        );
        assert_ne!(
            Palette::Rgb.hue(Hue::AccentDim),
            Palette::Rgb.hue(Hue::Accent),
            "at 24-bit the pre-run tier owns its own step, not a modifier"
        );
    }

    /// `auto` reads `COLORTERM`, tolerating case and surrounding whitespace; the two
    /// explicit words ignore it; and the setting word itself is afkd's own grammar, matched
    /// exactly, so a misspelling is a stamped fault rather than a silent guess. A config that
    /// never names the key gets the 16-colour render it painted before.
    #[test]
    fn from_setting_reads_the_three_words_against_colorterm() {
        use Palette::{Ansi, Rgb};
        // (setting, COLORTERM → depth, or `None` for a fault).
        type Case = (&'static str, Option<&'static [u8]>, Option<Palette>);
        let cases: [Case; 22] = [
            ("auto", Some(b"truecolor"), Some(Rgb)),
            ("auto", Some(b"24bit"), Some(Rgb)),
            ("auto", Some(b"TrueColor"), Some(Rgb)),
            ("auto", Some(b"  truecolor  "), Some(Rgb)),
            ("auto", Some(b"24BIT"), Some(Rgb)),
            ("auto", Some(b""), Some(Ansi)),
            ("auto", Some(b"256color"), Some(Ansi)),
            ("auto", Some(b"truecolour"), Some(Ansi)),
            ("auto", Some(b"24"), Some(Ansi)),
            ("auto", None, Some(Ansi)),
            // A non-UTF-8 value is lossily read and simply does not match.
            ("auto", Some(b"true\xffcolor"), Some(Ansi)),
            ("ansi", Some(b"truecolor"), Some(Ansi)),
            ("ansi", None, Some(Ansi)),
            ("truecolor", Some(b""), Some(Rgb)),
            ("truecolor", None, Some(Rgb)),
            ("", Some(b"truecolor"), None),
            ("Truecolor", Some(b"truecolor"), None),
            (" truecolor", Some(b"truecolor"), None),
            ("truecolour", Some(b"truecolor"), None),
            ("ANSI", Some(b"truecolor"), None),
            ("Auto", Some(b"truecolor"), None),
            ("rgb", Some(b"truecolor"), None),
        ];
        for (word, var, want) in cases {
            assert_eq!(
                from_setting(word, var.map(OsStr::from_bytes)),
                want,
                "{word:?} with COLORTERM={var:?}"
            );
        }
        assert_eq!(Palette::default(), Ansi);
    }
}

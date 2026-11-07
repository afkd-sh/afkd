//! The dashboard's colour vocabulary: [`Palette`] is the depth (plain, 16-colour ANSI, or
//! 24-bit), [`Hue`] the role a coloured cell plays at both coloured depths, and [`Night`] a
//! role only the 24-bit night look paints. The shell picks a role and this module spells it,
//! so the crate names a `Color::` literal in this one file. The `Rgb` arm assumes a dark
//! ground, which is why it is opt-in: a light theme can remap a named ANSI colour but not an
//! RGB triple.

use std::ffi::{OsStr, OsString};

use ratatui::{buffer::Buffer, style::Color};

/// The palette depth the shell paints from. There is no `Auto` variant: `auto` is resolved
/// against the environment once, in [`from_setting`], so nothing below reads it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Palette {
    /// No colour at all: the `NO_COLOR` render, where `BOLD`/`DIM` carry every signal.
    Plain,
    /// The 16-colour ANSI palette, the default.
    #[default]
    Ansi,
    /// The 24-bit palette, asked for by `top { color truecolor }`: the night look.
    Rgb,
}

/// A hue role: what a coloured cell means, independent of which triple spells it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Hue {
    /// afkd's accent: `▶ Busy`, and the held run of a lane's `Usage`.
    Accent,
    /// The pre-run tier: `▷ Queued`/`◎ Checking`, and a lane's waiting pips. Under
    /// [`Palette::Ansi`] it is the accent itself, since sixteen colours have no second blue;
    /// the `DIM` baseline separates them. At 24-bit it is a purple of its own, which the
    /// host-load strip's mem lane wears too.
    PreRun,
    /// A transition in flight: `◌ Starting`/`■ Stopping`, a recovered `↻` node, and at 24-bit
    /// the header's cost.
    Caution,
    /// A fault: `✕ Crashed`, a failed/killed trace node, and at 24-bit the header's down count.
    Alarm,
    /// Health: the header's running dot, an `Ok` trace node, and at 24-bit the up count and
    /// the host-load strip's two net lanes.
    Ok,
    /// Secondary text: a live but unoccupied service's `● Idle`, whose dot takes [`Hue::Ok`]
    /// at 24-bit, and there a trigger that is not a plugin's.
    Secondary,
    /// De-emphasis: `□ Stopped`, a receded row or cell, an unavailable key hint, the quiet
    /// trace-node statuses, and at 24-bit the header's `·` separators and a plugin trigger's
    /// `@scope/`.
    Faint,
    /// A structurally whitened cell: a live key hint, the selected tree label.
    Bright,
    /// The selected row's background bar. Used on the `bg` axis, never the `fg` one.
    Selection,
    /// The terminal's own foreground (`Color::Reset`), the tree connector's deliberate
    /// non-choice; pinning it to a triple is the tint it was peeled off to escape. At 24-bit
    /// the night ground paints it as text, like every other cell no role hues.
    Inherit,
}

/// A role only the 24-bit night look paints. It has no 16-colour spelling: at 16 colours and
/// under `NO_COLOR` the cell it would hue keeps the look it has there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Night {
    /// The ground: every cell no other role hues, which [`paint_ground`] fills.
    Text,
    /// The column headers, and a fresh `Last Activity` or a soon `Next`.
    Muted,
    /// The `─` rules under the host-load strip and above the footer.
    Rule,
    /// A plugin trigger's name, after its faint `@scope/`, and the host-load strip's cpu lane.
    Plugin,
    /// A parked, clean service's `◇` row mark.
    Mark,
    /// A lane's free capacity, the `▯` run of its `Usage`.
    Free,
    /// The chip each host-load lane sits on: its bars' background and its caps' fg.
    Chip,
}

/// The selected row's background bar: a steel blue, a hue rather than a gray so it reads on
/// both pure black and themed-dark grounds, and darker than every status fg so each stays
/// legible on it. `Stopped`'s `DarkGray` sinks into it, so a selected stopped row drops its
/// recede instead.
pub(crate) const SELECTION_BG: Color = Color::Indexed(24);

/// The 16-colour spelling of each role.
const fn ansi(role: Hue) -> Color {
    match role {
        // No second blue among sixteen colours, so the pre-run tier keeps the accent and
        // rides its `DIM`.
        Hue::Accent | Hue::PreRun => Color::Cyan,
        Hue::Caution => Color::Yellow,
        Hue::Alarm => Color::Red,
        Hue::Ok => Color::Green,
        Hue::Secondary => Color::Gray,
        Hue::Faint => Color::DarkGray,
        Hue::Bright => Color::White,
        Hue::Selection => SELECTION_BG,
        Hue::Inherit => Color::Reset,
    }
}

/// The 24-bit spelling of each role: the night look, tuned on a dark ground (`#0d1117`). The
/// selection bar is a blue-black a step above that ground, so every status fg stays legible on
/// it, and the faint step sits below the text, the secondary and the muted ones.
const fn rgb(role: Hue) -> Color {
    match role {
        Hue::Accent => Color::from_u32(0x007a_a2f7),
        Hue::PreRun => Color::from_u32(0x00bb_9af7),
        Hue::Caution => Color::from_u32(0x00e0_af68),
        Hue::Alarm => Color::from_u32(0x00f7_768e),
        Hue::Ok => Color::from_u32(0x009e_ce6a),
        Hue::Secondary => Color::from_u32(0x00a9_b1d6),
        Hue::Faint => Color::from_u32(0x0056_5f89),
        Hue::Bright => Color::from_u32(0x00f0_f6fc),
        Hue::Selection => Color::from_u32(0x0023_2a45),
        Hue::Inherit => Color::Reset,
    }
}

/// The 24-bit spelling of each night-only role.
const fn night_rgb(role: Night) -> Color {
    match role {
        Night::Text => Color::from_u32(0x00c0_caf5),
        Night::Muted => Color::from_u32(0x0073_7aa2),
        Night::Rule => Color::from_u32(0x0029_2e42),
        Night::Plugin => Color::from_u32(0x007d_cfff),
        Night::Mark => Color::from_u32(0x003d_59a1),
        Night::Free => Color::from_u32(0x003b_4261),
        Night::Chip => Color::from_u32(0x001f_2335),
    }
}

impl Palette {
    /// Whether any hue is emitted at all.
    #[must_use]
    pub const fn on(self) -> bool {
        !matches!(self, Self::Plain)
    }

    /// The colour this depth spells `role` in, or `None` under [`Palette::Plain`],
    /// where the caller keeps its `BOLD`/`DIM` baseline and lays no hue over it.
    pub(crate) const fn hue(self, role: Hue) -> Option<Color> {
        match self {
            Self::Plain => None,
            _ => Some(self.always_hue(role)),
        }
    }

    /// The colour for `role` even under [`Palette::Plain`], where it falls back to the
    /// 16-colour spelling. Only for the receded-cell mute: off the selection bar the muted fg
    /// is the recede, and `REVERSED` is already spent on the selection.
    pub(crate) const fn always_hue(self, role: Hue) -> Color {
        match self {
            Self::Plain | Self::Ansi => ansi(role),
            Self::Rgb => rgb(role),
        }
    }

    /// Whether this depth wears the night look: true only for [`Palette::Rgb`]. Every cue the
    /// 16-colour and `NO_COLOR` renders do not draw (a rule, `0 down`, a two-tone trigger)
    /// reads this one predicate.
    #[must_use]
    pub(crate) const fn night(self) -> bool {
        matches!(self, Self::Rgb)
    }

    /// The colour this depth spells the night-only `role` in, or `None` below 24-bit, where
    /// the cell keeps the look it has there.
    pub(crate) const fn night_hue(self, role: Night) -> Option<Color> {
        match self {
            Self::Rgb => Some(night_rgb(role)),
            Self::Plain | Self::Ansi => None,
        }
    }
}

/// Lays the night ground under a finished frame: at 24-bit every cell whose fg no role chose
/// (`Color::Reset`) takes [`Night::Text`], so the board's text is one tone on any terminal
/// theme. Below 24-bit it touches nothing, and an unhued cell keeps the terminal's own fg.
pub(crate) fn paint_ground(buf: &mut Buffer, palette: Palette) {
    let Some(text) = palette.night_hue(Night::Text) else {
        return;
    };
    for cell in &mut buf.content {
        if cell.fg == Color::Reset {
            cell.fg = text;
        }
    }
}

/// Whether the terminal the environment names, read through `var`, draws the Powerline caps
/// `U+E0B6`/`U+E0B4` itself, so a host-load chip can wear round ends: a `TERM` of
/// `xterm-kitty` or `xterm-ghostty`, a `TERM_PROGRAM` of `ghostty` or `WezTerm`, or a
/// non-empty `WT_SESSION` (Windows Terminal). Each value is a terminal's own spelling, so it
/// is matched exactly. Anywhere else the glyph would come from the font, and no font macOS
/// ships carries it, so the chip takes square ends there rather than risk a missing glyph.
pub(crate) fn draws_round_caps(var: impl Fn(&str) -> Option<OsString>) -> bool {
    let names = |name: &str, terminals: &[&str]| {
        var(name).is_some_and(|v| terminals.iter().any(|t| v == *t))
    };
    names("TERM", &["xterm-kitty", "xterm-ghostty"])
        || names("TERM_PROGRAM", &["ghostty", "WezTerm"])
        || var("WT_SESSION").is_some_and(|v| !v.is_empty())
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
    /// predates the night look, the RGB column the hexes `docs/tui-style.md` §5 quotes, and
    /// `Plain` spells nothing — except through `always_hue`, which falls back to ANSI so the
    /// one caller painting under `NO_COLOR` stays byte-identical. The night-only roles spell
    /// only at 24-bit.
    #[test]
    fn every_role_spells_its_contract_colour_on_every_arm() {
        let roles = [
            (Hue::Accent, Color::Cyan, Color::Rgb(0x7a, 0xa2, 0xf7)),
            // The pre-run tier aliases the accent at sixteen colours (no second blue).
            (Hue::PreRun, Color::Cyan, Color::Rgb(0xbb, 0x9a, 0xf7)),
            (Hue::Caution, Color::Yellow, Color::Rgb(0xe0, 0xaf, 0x68)),
            (Hue::Alarm, Color::Red, Color::Rgb(0xf7, 0x76, 0x8e)),
            (Hue::Ok, Color::Green, Color::Rgb(0x9e, 0xce, 0x6a)),
            (Hue::Secondary, Color::Gray, Color::Rgb(0xa9, 0xb1, 0xd6)),
            (Hue::Faint, Color::DarkGray, Color::Rgb(0x56, 0x5f, 0x89)),
            (Hue::Bright, Color::White, Color::Rgb(0xf0, 0xf6, 0xfc)),
            (
                Hue::Selection,
                Color::Indexed(24),
                Color::Rgb(0x23, 0x2a, 0x45),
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
        let night = [
            (Night::Text, Color::Rgb(0xc0, 0xca, 0xf5)),
            (Night::Muted, Color::Rgb(0x73, 0x7a, 0xa2)),
            (Night::Rule, Color::Rgb(0x29, 0x2e, 0x42)),
            (Night::Plugin, Color::Rgb(0x7d, 0xcf, 0xff)),
            (Night::Mark, Color::Rgb(0x3d, 0x59, 0xa1)),
            (Night::Free, Color::Rgb(0x3b, 0x42, 0x61)),
            (Night::Chip, Color::Rgb(0x1f, 0x23, 0x35)),
        ];
        for (role, rgb) in night {
            assert_eq!(Palette::Plain.night_hue(role), None, "{role:?} under Plain");
            assert_eq!(Palette::Ansi.night_hue(role), None, "{role:?} under Ansi");
            assert_eq!(
                Palette::Rgb.night_hue(role),
                Some(rgb),
                "{role:?} under Rgb"
            );
        }
        // `on()` is exactly "not `Plain`" — the predicate every `if color` became — and
        // `night()` exactly `Rgb`.
        let depths = [Palette::Plain, Palette::Ansi, Palette::Rgb];
        assert_eq!(depths.map(Palette::on), [false, true, true]);
        assert_eq!(depths.map(Palette::night), [false, false, true]);
    }

    /// No coloured arm reuses one triple for two roles: one spelling per meaning — bar
    /// `Inherit`, the deliberate non-choice, and bar the one documented alias, `PreRun` under
    /// `Ansi`, which has no second blue to name and is separated by the shell's `DIM` baseline
    /// instead. At 24-bit the night-only roles join the sweep. The alias is then asserted
    /// **positively** in both directions below, so it stays a pinned decision rather than a
    /// hole: an accidental future collision still fails here, and a change that split the
    /// alias fails there.
    #[test]
    fn no_two_roles_share_a_spelling_within_an_arm() {
        let hues = [
            Hue::Accent,
            Hue::PreRun,
            Hue::Caution,
            Hue::Alarm,
            Hue::Ok,
            Hue::Secondary,
            Hue::Faint,
            Hue::Bright,
            Hue::Selection,
        ];
        let nights = [
            Night::Text,
            Night::Muted,
            Night::Rule,
            Night::Plugin,
            Night::Mark,
            Night::Free,
            Night::Chip,
        ];
        for depth in [Palette::Ansi, Palette::Rgb] {
            let spelled: Vec<(String, Option<Color>)> = hues
                .iter()
                .map(|&role| (format!("{role:?}"), depth.hue(role)))
                .chain(
                    nights
                        .iter()
                        .filter(|_| depth.night())
                        .map(|&role| (format!("Night::{role:?}"), depth.night_hue(role))),
                )
                .collect();
            for (i, (ra, a)) in spelled.iter().enumerate() {
                for (rb, b) in &spelled[i + 1..] {
                    // The accent pair is the exemption, and only in the 16-colour arm.
                    let pair = [ra.as_str(), rb.as_str()];
                    let aliased = depth == Palette::Ansi
                        && (pair == ["Accent", "PreRun"] || pair == ["PreRun", "Accent"]);
                    if aliased {
                        continue;
                    }
                    assert_ne!(a, b, "{depth:?} spells {ra} and {rb} the same");
                }
            }
        }
        // The exemption, stated as the decision it is: one spelling at sixteen colours, two
        // at 24-bit — which is the whole of what this role buys.
        assert_eq!(
            Palette::Ansi.hue(Hue::PreRun),
            Palette::Ansi.hue(Hue::Accent),
            "the 16-colour arm has no second blue, so the pre-run tier keeps the accent"
        );
        assert_ne!(
            Palette::Rgb.hue(Hue::PreRun),
            Palette::Rgb.hue(Hue::Accent),
            "at 24-bit the pre-run tier owns its own hue, not a modifier"
        );
    }

    /// The ground fills exactly the cells no role hued, and only at 24-bit: a `Reset` fg turns
    /// to the night text, a hued fg and every background stay, and at 16 colours and under
    /// `NO_COLOR` the buffer comes back untouched.
    #[test]
    fn the_ground_fills_only_unhued_cells_at_night() {
        use ratatui::layout::Rect;
        let accent = Palette::Rgb.hue(Hue::Accent).unwrap();
        let bar = Palette::Rgb.hue(Hue::Selection).unwrap();
        let board = || {
            let mut buf = Buffer::empty(Rect::new(0, 0, 3, 1));
            buf.set_string(0, 0, "a▶b", ratatui::style::Style::default());
            buf.content[1].fg = accent;
            buf.content[2].bg = bar;
            buf
        };
        for depth in [Palette::Plain, Palette::Ansi] {
            let mut buf = board();
            paint_ground(&mut buf, depth);
            assert_eq!(buf, board(), "{depth:?} lays no ground");
        }
        let mut buf = board();
        paint_ground(&mut buf, Palette::Rgb);
        let text = Color::Rgb(0xc0, 0xca, 0xf5);
        let looks: Vec<(&str, Color, Color)> = buf
            .content
            .iter()
            .map(|c| (c.symbol(), c.fg, c.bg))
            .collect();
        assert_eq!(
            looks,
            [
                ("a", text, Color::Reset),
                ("▶", accent, Color::Reset),
                ("b", text, bar),
            ],
            "the ground fills the unhued fgs and nothing else"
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

    /// The caps are round only where the environment names a terminal that draws them
    /// itself, each by its own exact spelling: an empty `WT_SESSION` is no session, and a
    /// recased `TERM` is no terminal's. Everywhere else (iTerm2, the macOS Terminal, tmux, a
    /// 256-colour xterm, nothing set at all) the chip takes square ends.
    #[test]
    fn draws_round_caps_names_the_terminals_that_draw_them() {
        let cases: [(&[(&str, &str)], bool); 13] = [
            (&[("TERM", "xterm-kitty")], true),
            (&[("TERM", "xterm-ghostty")], true),
            (&[("TERM_PROGRAM", "ghostty")], true),
            (&[("TERM_PROGRAM", "WezTerm")], true),
            (
                &[("WT_SESSION", "9f2c6a0e-4b1d-4c8e-a3f7-0d5e1b2c3a4f")],
                true,
            ),
            (
                &[("TERM", "xterm-256color"), ("TERM_PROGRAM", "WezTerm")],
                true,
            ),
            (&[("TERM", "xterm-256color")], false),
            (&[("TERM", "tmux-256color")], false),
            (&[("TERM_PROGRAM", "iTerm.app")], false),
            (&[("TERM_PROGRAM", "Apple_Terminal")], false),
            (&[("WT_SESSION", "")], false),
            (&[("TERM", "XTERM-KITTY")], false),
            (&[], false),
        ];
        for (env, want) in cases {
            let var = |name: &str| {
                env.iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| OsString::from(v))
            };
            assert_eq!(draws_round_caps(var), want, "{env:?}");
        }
    }
}

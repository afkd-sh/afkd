//! The dashboard's colour vocabulary: [`Palette`] is the depth (plain, 16-colour ANSI, or
//! 24-bit on a dark or a light ground), [`Hue`] the role a coloured cell plays at every
//! coloured depth, and [`Tone`] a role only the 24-bit palettes paint. The shell picks a role
//! and this module spells it, so the crate names a `Color::` literal in this one file. A
//! 24-bit arm is tuned for one ground, so it is picked only when the terminal advertises
//! 24-bit colour and says which ground it has ([`Palette::for_background`]): a light theme
//! can remap a named ANSI colour but not an RGB triple.

use std::ffi::{OsStr, OsString};

use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};

/// The palette depth the shell paints from. There is no `Auto` variant: the terminal's depth
/// is read from the environment once, in [`detect`], so nothing below reads it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Palette {
    /// No colour at all: the `NO_COLOR` render, where `BOLD`/`DIM` carry every signal.
    Plain,
    /// The 16-colour ANSI palette, the default.
    #[default]
    Ansi,
    /// The 24-bit palette on a dark ground: the night look. [`detect`] returns it when the
    /// terminal advertises 24-bit colour, and the shell keeps it when the terminal says its
    /// background is dark.
    Night,
    /// The 24-bit palette on a light ground: the night look's roles in triples tuned on white,
    /// picked when the terminal says its background is light.
    Day,
}

/// A hue role: what a coloured cell means, independent of which triple spells it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Hue {
    /// afkd's accent: `▶ Busy`, the held run of a lane's `Usage`, and an executing `◆` row
    /// mark, and below 24-bit a parked `◇` one too.
    Accent,
    /// The pre-run tier: `▷ Queued`/`◎ Checking`, and a lane's waiting pips. Under
    /// [`Palette::Ansi`] it is the accent itself, since sixteen colours have no second blue;
    /// the `DIM` baseline separates them. At 24-bit it is a purple of its own, which the
    /// host-load strip's mem lane wears too.
    PreRun,
    /// A transition in flight: `◌ Starting`/`■ Stopping`, a recovered `↻` node, and at 24-bit
    /// the header's cost.
    Caution,
    /// A fault: `✕ Crashed`, a troubled `◇`/`◆` row mark, a failed/killed trace node, and at
    /// 24-bit a faulted header down count.
    Alarm,
    /// Health: the header's running dot, an `Ok` trace node, and at 24-bit the up count and
    /// the host-load strip's two net lanes.
    Ok,
    /// Secondary text: a live but unoccupied service's `● Idle`, whose dot takes [`Hue::Ok`]
    /// at 24-bit, and there a trigger that is not a plugin's.
    Secondary,
    /// De-emphasis: `□ Stopped` and its `▫` row mark, a receded row or cell, the quiet
    /// trace-node statuses, below 24-bit a key the selection cannot take, and at 24-bit the
    /// header's `·` separators and a plugin trigger's `@scope/`.
    Faint,
    /// A structurally whitened cell: a live key hint, its key and label, and the selected tree
    /// label.
    Bright,
    /// The selected row's background bar. Used on the `bg` axis, never the `fg` one.
    Selection,
    /// The terminal's own foreground (`Color::Reset`), the tree connector's deliberate
    /// non-choice; pinning it to a triple is the tint it was peeled off to escape. At 24-bit
    /// the night ground paints it as text, like every other cell no role hues.
    Inherit,
}

/// A role only the 24-bit palettes paint. It has no 16-colour spelling: at 16 colours and
/// under `NO_COLOR` the cell it would hue keeps the look it has there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Tone {
    /// The ground: every cell no other role hues, which [`paint_ground`] fills.
    Text,
    /// The column headers, and a fresh `Last Activity` or a soon `Next`.
    Muted,
    /// The `─` rules under the host-load strip and above the footer, and the chip under a live
    /// key badge.
    Rule,
    /// A plugin trigger's name, after its faint `@scope/`, and the host-load strip's cpu lane.
    Plugin,
    /// A parked, clean service's `◇` row mark at 24-bit; below it the mark takes the accent.
    Mark,
    /// A lane's free capacity, the `▯` run of its `Usage`, and a key the selection cannot take,
    /// its key and label in either footer: the darkest step that still reads as text.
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
const fn night(role: Hue) -> Color {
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

/// The night spelling of each 24-bit-only role.
const fn night_tone(role: Tone) -> Color {
    match role {
        Tone::Text => Color::from_u32(0x00c0_caf5),
        Tone::Muted => Color::from_u32(0x0073_7aa2),
        Tone::Rule => Color::from_u32(0x0029_2e42),
        Tone::Plugin => Color::from_u32(0x007d_cfff),
        Tone::Mark => Color::from_u32(0x003d_59a1),
        Tone::Free => Color::from_u32(0x003b_4261),
        Tone::Chip => Color::from_u32(0x001f_2335),
    }
}

/// The 24-bit spelling of each role on a light ground: the day look, tuned on white. Every
/// role that colours text reads at 4.5:1 or better there, and the accent on the selection
/// bar too; the faint step recedes below that, as it does at night.
const fn day(role: Hue) -> Color {
    match role {
        Hue::Accent => Color::from_u32(0x0022_5ec8),
        Hue::PreRun => Color::from_u32(0x0084_40dc),
        Hue::Caution => Color::from_u32(0x0096_6000),
        Hue::Alarm => Color::from_u32(0x00c4_234f),
        Hue::Ok => Color::from_u32(0x003d_7a28),
        Hue::Secondary => Color::from_u32(0x004e_567e),
        Hue::Faint => Color::from_u32(0x007c_83a8),
        Hue::Bright => Color::from_u32(0x001a_1b26),
        Hue::Selection => Color::from_u32(0x00de_e8fc),
        Hue::Inherit => Color::Reset,
    }
}

/// The day spelling of each 24-bit-only role.
const fn day_tone(role: Tone) -> Color {
    match role {
        Tone::Text => Color::from_u32(0x0034_3b58),
        Tone::Muted => Color::from_u32(0x0068_709a),
        Tone::Rule => Color::from_u32(0x00d0_d5e3),
        Tone::Plugin => Color::from_u32(0x0000_7197),
        Tone::Mark => Color::from_u32(0x0092_a6d5),
        Tone::Free => Color::from_u32(0x00a8_aecb),
        Tone::Chip => Color::from_u32(0x00e4_e6f0),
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
            Self::Night => night(role),
            Self::Day => day(role),
        }
    }

    /// Whether this depth paints 24-bit colour: true for [`Palette::Night`] and
    /// [`Palette::Day`]. Every cue the 16-colour and `NO_COLOR` renders do not draw (a rule,
    /// `0 down`, a two-tone trigger) reads this one predicate.
    #[must_use]
    pub(crate) const fn truecolor(self) -> bool {
        matches!(self, Self::Night | Self::Day)
    }

    /// The colour this depth spells the 24-bit-only `role` in, or `None` below 24-bit, where
    /// the cell keeps the look it has there.
    pub(crate) const fn tone_hue(self, role: Tone) -> Option<Color> {
        match self {
            Self::Night => Some(night_tone(role)),
            Self::Day => Some(day_tone(role)),
            Self::Plain | Self::Ansi => None,
        }
    }

    /// The depth to paint on the terminal's ground: a 24-bit request becomes [`Palette::Day`]
    /// when `ask` brings back an OSC 11 reply whose relative luminance is above one half,
    /// [`Palette::Night`] when it is at or below, and [`Palette::Ansi`] when there is no
    /// reply or it does not parse, since the 16-colour render follows the terminal's own
    /// theme rather than guessing a ground. `Plain` and `Ansi` come back as they are, and
    /// `ask` is never called for them, so `NO_COLOR` and a terminal without 24-bit colour
    /// are never asked.
    #[must_use]
    pub(crate) fn for_background(self, ask: impl FnOnce() -> Option<Vec<u8>>) -> Self {
        match self {
            Self::Plain | Self::Ansi => self,
            Self::Night | Self::Day => {
                let reply = ask();
                match reply
                    .as_deref()
                    .and_then(background_reply)
                    .and_then(background_luminance)
                {
                    Some(luminance) if luminance > 0.5 => Self::Day,
                    Some(_) => Self::Night,
                    None => Self::Ansi,
                }
            }
        }
    }
}

/// The OSC 11 reply's introducer: `ESC ] 11 ;`.
const OSC_11: &[u8] = b"\x1b]11;";

/// The body of the first OSC 11 reply in `buf`, between `ESC ] 11 ;` and the first BEL or
/// `ESC \` after it, or `None` while no terminated reply is in `buf`. Bytes before the
/// introducer, such as a key typed while top waited, are skipped. The query's walk of the same
/// grammar (`reply::Owed`) decides how far to read, and its tests pin the two to the same body.
pub(crate) fn background_reply(buf: &[u8]) -> Option<&[u8]> {
    let start = buf.windows(OSC_11.len()).position(|w| w == OSC_11)? + OSC_11.len();
    let body = &buf[start..];
    (0..body.len())
        .find(|&i| body[i] == 0x07 || body[i..].starts_with(b"\x1b\\"))
        .map(|end| &body[..end])
}

/// The relative luminance of an OSC 11 body, `rgb:R/G/B` with each channel one to four hex
/// digits scaled by its own maximum, the `XParseColor` form terminals reply in. Anything else,
/// `rgba:` or a missing, empty, overlong or non-hex channel, is `None`.
fn background_luminance(body: &[u8]) -> Option<f64> {
    let channels = body.strip_prefix(b"rgb:")?;
    let mut parts = channels.split(|&b| b == b'/');
    let mut rgb = [0.0; 3];
    for c in &mut rgb {
        let hex = parts.next()?;
        if !(1..=4).contains(&hex.len()) {
            return None;
        }
        let value = hex
            .iter()
            .try_fold(0u32, |acc, &d| Some(acc << 4 | char::from(d).to_digit(16)?))?;
        let max = (1u32 << (4 * hex.len())) - 1;
        *c = f64::from(value) / f64::from(max);
    }
    if parts.next().is_some() {
        return None;
    }
    Some(relative_luminance(rgb))
}

/// The WCAG relative luminance of an sRGB colour whose channels run from 0 to 1.
fn relative_luminance(channels: [f64; 3]) -> f64 {
    let [r, g, b] = channels.map(|c| {
        if c <= 0.040_45 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// Lays the 24-bit ground under a finished frame: every cell whose fg no role chose
/// (`Color::Reset`) takes [`Tone::Text`], so the board's text is one tone on any terminal
/// theme. At day a bold cell in the text tone, the ground's or one set to it, takes
/// [`Hue::Bright`] instead: on a light ground the darkest step carries a bold cell's weight,
/// as the header name, the selected row's name and the key badges' keys wear it. At night bold
/// text stays the text tone. Below 24-bit it touches nothing, and an unhued cell keeps the
/// terminal's own fg.
pub(crate) fn paint_ground(buf: &mut Buffer, palette: Palette) {
    let Some(text) = palette.tone_hue(Tone::Text) else {
        return;
    };
    let bold = match palette {
        Palette::Day => day(Hue::Bright),
        Palette::Plain | Palette::Ansi | Palette::Night => text,
    };
    for cell in &mut buf.content {
        if cell.fg == Color::Reset || cell.fg == text {
            cell.fg = if cell.modifier.contains(Modifier::BOLD) {
                bold
            } else {
                text
            };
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
/// the environment's spelling is not afkd's.
fn truecolor_advertised(var: Option<&OsStr>) -> bool {
    var.is_some_and(|v| {
        let v = v.to_string_lossy();
        let v = v.trim();
        v.eq_ignore_ascii_case("truecolor") || v.eq_ignore_ascii_case("24bit")
    })
}

/// The best palette the terminal supports, read off `colorterm`: [`Palette::Night`] when it
/// advertises 24-bit colour, else [`Palette::Ansi`]. `NO_COLOR` is the shell's to apply on
/// top, since it outranks any depth.
#[must_use]
pub fn detect(colorterm: Option<&OsStr>) -> Palette {
    if truecolor_advertised(colorterm) {
        Palette::Night
    } else {
        Palette::Ansi
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStrExt;

    use super::*;

    /// Every role's spelling on every arm: the ANSI column is the 16-colour render that
    /// predates the night look, the night and day columns the hexes `docs/tui-style.md` §5
    /// quotes, and `Plain` spells nothing — except through `always_hue`, which falls back to
    /// ANSI so the one caller painting under `NO_COLOR` stays byte-identical. The 24-bit-only
    /// roles spell only at 24-bit.
    #[test]
    fn every_role_spells_its_contract_colour_on_every_arm() {
        let roles = [
            (
                Hue::Accent,
                Color::Cyan,
                Color::Rgb(0x7a, 0xa2, 0xf7),
                Color::Rgb(0x22, 0x5e, 0xc8),
            ),
            // The pre-run tier aliases the accent at sixteen colours (no second blue).
            (
                Hue::PreRun,
                Color::Cyan,
                Color::Rgb(0xbb, 0x9a, 0xf7),
                Color::Rgb(0x84, 0x40, 0xdc),
            ),
            (
                Hue::Caution,
                Color::Yellow,
                Color::Rgb(0xe0, 0xaf, 0x68),
                Color::Rgb(0x96, 0x60, 0x00),
            ),
            (
                Hue::Alarm,
                Color::Red,
                Color::Rgb(0xf7, 0x76, 0x8e),
                Color::Rgb(0xc4, 0x23, 0x4f),
            ),
            (
                Hue::Ok,
                Color::Green,
                Color::Rgb(0x9e, 0xce, 0x6a),
                Color::Rgb(0x3d, 0x7a, 0x28),
            ),
            (
                Hue::Secondary,
                Color::Gray,
                Color::Rgb(0xa9, 0xb1, 0xd6),
                Color::Rgb(0x4e, 0x56, 0x7e),
            ),
            (
                Hue::Faint,
                Color::DarkGray,
                Color::Rgb(0x56, 0x5f, 0x89),
                Color::Rgb(0x7c, 0x83, 0xa8),
            ),
            (
                Hue::Bright,
                Color::White,
                Color::Rgb(0xf0, 0xf6, 0xfc),
                Color::Rgb(0x1a, 0x1b, 0x26),
            ),
            (
                Hue::Selection,
                Color::Indexed(24),
                Color::Rgb(0x23, 0x2a, 0x45),
                Color::Rgb(0xde, 0xe8, 0xfc),
            ),
            // The connector's non-choice: the terminal's own fg in every coloured arm.
            (Hue::Inherit, Color::Reset, Color::Reset, Color::Reset),
        ];
        for (role, ansi, rgb, day) in roles {
            assert_eq!(Palette::Plain.hue(role), None, "{role:?} under Plain");
            assert_eq!(Palette::Ansi.hue(role), Some(ansi), "{role:?} under Ansi");
            assert_eq!(Palette::Night.hue(role), Some(rgb), "{role:?} under Night");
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
            assert_eq!(
                Palette::Night.always_hue(role),
                rgb,
                "{role:?} always, Night"
            );
            assert_eq!(Palette::Day.hue(role), Some(day), "{role:?} under Day");
            assert_eq!(Palette::Day.always_hue(role), day, "{role:?} always, Day");
        }
        let tones = [
            (
                Tone::Text,
                Color::Rgb(0xc0, 0xca, 0xf5),
                Color::Rgb(0x34, 0x3b, 0x58),
            ),
            (
                Tone::Muted,
                Color::Rgb(0x73, 0x7a, 0xa2),
                Color::Rgb(0x68, 0x70, 0x9a),
            ),
            (
                Tone::Rule,
                Color::Rgb(0x29, 0x2e, 0x42),
                Color::Rgb(0xd0, 0xd5, 0xe3),
            ),
            (
                Tone::Plugin,
                Color::Rgb(0x7d, 0xcf, 0xff),
                Color::Rgb(0x00, 0x71, 0x97),
            ),
            (
                Tone::Mark,
                Color::Rgb(0x3d, 0x59, 0xa1),
                Color::Rgb(0x92, 0xa6, 0xd5),
            ),
            (
                Tone::Free,
                Color::Rgb(0x3b, 0x42, 0x61),
                Color::Rgb(0xa8, 0xae, 0xcb),
            ),
            (
                Tone::Chip,
                Color::Rgb(0x1f, 0x23, 0x35),
                Color::Rgb(0xe4, 0xe6, 0xf0),
            ),
        ];
        for (role, rgb, day) in tones {
            assert_eq!(Palette::Plain.tone_hue(role), None, "{role:?} under Plain");
            assert_eq!(Palette::Ansi.tone_hue(role), None, "{role:?} under Ansi");
            assert_eq!(
                Palette::Night.tone_hue(role),
                Some(rgb),
                "{role:?} under Night"
            );
            assert_eq!(Palette::Day.tone_hue(role), Some(day), "{role:?} under Day");
        }
        // `on()` is exactly "not `Plain`" — the predicate every `if color` became — and
        // `truecolor()` exactly the two 24-bit arms.
        let depths = [Palette::Plain, Palette::Ansi, Palette::Night, Palette::Day];
        assert_eq!(depths.map(Palette::on), [false, true, true, true]);
        assert_eq!(depths.map(Palette::truecolor), [false, false, true, true]);
    }

    /// The channels of a 24-bit spelling, from 0 to 1.
    fn channels(colour: Color) -> [f64; 3] {
        let Color::Rgb(r, g, b) = colour else {
            panic!("{colour:?} is not a triple");
        };
        [r, g, b].map(|c| f64::from(c) / 255.0)
    }

    /// The WCAG contrast ratio of two colours.
    fn contrast(a: Color, b: Color) -> f64 {
        let (la, lb) = (
            relative_luminance(channels(a)),
            relative_luminance(channels(b)),
        );
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    /// Every day role that colours text reads at 4.5:1 or better on white, and the accent on
    /// the selection bar too. The low set is the night's own recede set, low on purpose: the
    /// faint step, the rule, the mark and free capacity, each below 4.5:1, and the selection
    /// and chip grounds, which colour no text.
    #[test]
    fn the_day_text_roles_read_on_white() {
        let white = Color::Rgb(0xff, 0xff, 0xff);
        let day = Palette::Day;
        let text = [
            Hue::Accent,
            Hue::PreRun,
            Hue::Caution,
            Hue::Alarm,
            Hue::Ok,
            Hue::Secondary,
            Hue::Bright,
        ]
        .map(|role| (format!("{role:?}"), day.always_hue(role)))
        .into_iter()
        .chain(
            [Tone::Text, Tone::Muted, Tone::Plugin]
                .map(|role| (format!("Tone::{role:?}"), day.tone_hue(role).unwrap())),
        );
        for (role, colour) in text {
            let ratio = contrast(colour, white);
            assert!(ratio >= 4.5, "{role} is {ratio:.2}:1 on white");
        }
        let low = [
            ("Faint", day.always_hue(Hue::Faint)),
            ("Tone::Rule", day.tone_hue(Tone::Rule).unwrap()),
            ("Tone::Mark", day.tone_hue(Tone::Mark).unwrap()),
            ("Tone::Free", day.tone_hue(Tone::Free).unwrap()),
        ];
        for (role, colour) in low {
            let ratio = contrast(colour, white);
            assert!(ratio < 4.5, "{role} recedes, at {ratio:.2}:1 on white");
        }
        let bar = day.always_hue(Hue::Selection);
        let ratio = contrast(day.always_hue(Hue::Accent), bar);
        assert!(ratio >= 4.5, "the accent is {ratio:.2}:1 on the bar");
    }

    /// The terminal's OSC 11 answer picks the look: a white ground the day, a black one the
    /// night whether ST or BEL ends it, and a garbled reply or none the 16-colour render. The
    /// grammar is xterm's `rgb:` form, one to four hex digits a channel; everything else, an
    /// unterminated reply included, is garbled. A key typed before the reply is skipped.
    #[test]
    fn the_background_reply_picks_day_night_or_16_colours() {
        use Palette::{Ansi, Day, Night};
        let cases: [(&str, Option<&[u8]>, Palette); 17] = [
            ("white", Some(b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\"), Day),
            ("black", Some(b"\x1b]11;rgb:0000/0000/0000\x1b\\"), Night),
            (
                "BEL-ended black",
                Some(b"\x1b]11;rgb:0000/0000/0000\x07"),
                Night,
            ),
            ("garbled", Some(b"\x1b]11;rgb:zzzz/0000/0000\x1b\\"), Ansi),
            ("no reply", None, Ansi),
            (
                "rgba",
                Some(b"\x1b]11;rgba:ffff/ffff/ffff/ffff\x1b\\"),
                Ansi,
            ),
            ("two channels", Some(b"\x1b]11;rgb:ffff/ffff\x1b\\"), Ansi),
            (
                "five digits",
                Some(b"\x1b]11;rgb:fffff/ffff/ffff\x1b\\"),
                Ansi,
            ),
            (
                "an empty channel",
                Some(b"\x1b]11;rgb:ffff//ffff\x1b\\"),
                Ansi,
            ),
            (
                "four channels",
                Some(b"\x1b]11;rgb:ffff/ffff/ffff/ffff\x07"),
                Ansi,
            ),
            (
                "unterminated white",
                Some(b"\x1b]11;rgb:ffff/ffff/ffff"),
                Ansi,
            ),
            ("two-digit white", Some(b"\x1b]11;rgb:ff/ff/ff\x07"), Day),
            (
                "a key, then white",
                Some(b"j\x1b]11;rgb:ffff/ffff/ffff\x1b\\"),
                Day,
            ),
            // Either side of a luminance of one half: #bbbbbb is 0.497, #bcbcbc 0.503.
            (
                "just under half",
                Some(b"\x1b]11;rgb:bbbb/bbbb/bbbb\x07"),
                Night,
            ),
            (
                "just over half",
                Some(b"\x1b]11;rgb:bcbc/bcbc/bcbc\x07"),
                Day,
            ),
            // The grounds the two looks are tuned on.
            (
                "the night ground",
                Some(b"\x1b]11;rgb:0d0d/1111/1717\x1b\\"),
                Night,
            ),
            ("one-digit white", Some(b"\x1b]11;rgb:f/f/f\x07"), Day),
        ];
        for (what, reply, want) in cases {
            let ask = || reply.map(<[u8]>::to_vec);
            assert_eq!(Night.for_background(ask), want, "{what}, asked for Night");
            // The pick is total over the 24-bit request, so a `Day` request maps the same.
            assert_eq!(Day.for_background(ask), want, "{what}, asked for Day");
        }
    }

    /// Only a 24-bit request asks the terminal: `NO_COLOR` (`Plain`) and a terminal without
    /// 24-bit colour (`Ansi`) come back as they are and never call `ask`, and a 24-bit one
    /// asks exactly once.
    #[test]
    fn only_a_24_bit_request_asks_the_terminal() {
        for depth in [Palette::Plain, Palette::Ansi] {
            let kept = depth.for_background(|| panic!("{depth:?} asked the terminal"));
            assert_eq!(kept, depth, "{depth:?} is untouched");
        }
        let asked = std::cell::Cell::new(0);
        let picked = Palette::Night.for_background(|| {
            asked.set(asked.get() + 1);
            Some(b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\".to_vec())
        });
        assert_eq!((picked, asked.get()), (Palette::Day, 1), "asked once");
    }

    /// The reply's body runs to the first terminator after the introducer, and nothing is a
    /// reply until a terminator is in: the query's stop condition.
    #[test]
    fn background_reply_ends_at_the_first_terminator() {
        let cases: [(&[u8], Option<&[u8]>); 6] = [
            (b"\x1b]11;rgb:1/2/3\x1b\\j", Some(b"rgb:1/2/3")),
            (b"\x1b]11;rgb:1/2/3\x07\x1b\\", Some(b"rgb:1/2/3")),
            (b"jk\x1b]11;rgb:1/2/3\x07", Some(b"rgb:1/2/3")),
            (b"\x1b]11;rgb:1/2/3\x1b", None),
            (b"\x1b]11;rgb:1/2/3", None),
            (b"\x1b]1", None),
        ];
        for (buf, want) in cases {
            assert_eq!(background_reply(buf), want, "{:?}", buf.escape_ascii());
        }
    }

    /// No coloured arm reuses one triple for two roles: one spelling per meaning — bar
    /// `Inherit`, the deliberate non-choice, and bar the one documented alias, `PreRun` under
    /// `Ansi`, which has no second blue to name and is separated by the shell's `DIM` baseline
    /// instead. At 24-bit the 24-bit-only roles join the sweep. The alias is then asserted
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
            Tone::Text,
            Tone::Muted,
            Tone::Rule,
            Tone::Plugin,
            Tone::Mark,
            Tone::Free,
            Tone::Chip,
        ];
        for depth in [Palette::Ansi, Palette::Night, Palette::Day] {
            let spelled: Vec<(String, Option<Color>)> = hues
                .iter()
                .map(|&role| (format!("{role:?}"), depth.hue(role)))
                .chain(
                    nights
                        .iter()
                        .filter(|_| depth.truecolor())
                        .map(|&role| (format!("Tone::{role:?}"), depth.tone_hue(role))),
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
            Palette::Night.hue(Hue::PreRun),
            Palette::Night.hue(Hue::Accent),
            "at 24-bit the pre-run tier owns its own hue, not a modifier"
        );
    }

    /// The ground fills exactly the cells no role hued, and only at 24-bit: a `Reset` fg turns
    /// to the text tone, a hued fg and every background stay, and at 16 colours and under
    /// `NO_COLOR` the buffer comes back untouched. At night bold text stays the text tone; at
    /// day a bold cell in the text tone, unhued or set to it, wears bright, and a bold accent
    /// keeps its hue.
    #[test]
    fn the_ground_fills_only_unhued_cells_at_night() {
        use ratatui::layout::Rect;
        let board = |depth: Palette| {
            let mut buf = Buffer::empty(Rect::new(0, 0, 6, 1));
            buf.set_string(0, 0, "a▶bBTA", ratatui::style::Style::default());
            buf.content[1].fg = depth.always_hue(Hue::Accent);
            buf.content[2].bg = depth.always_hue(Hue::Selection);
            buf.content[3].modifier = Modifier::BOLD;
            if let Some(text) = depth.tone_hue(Tone::Text) {
                buf.content[4].fg = text;
            }
            buf.content[4].modifier = Modifier::BOLD;
            buf.content[5].fg = depth.always_hue(Hue::Accent);
            buf.content[5].modifier = Modifier::BOLD;
            buf
        };
        for depth in [Palette::Plain, Palette::Ansi] {
            let mut buf = board(depth);
            paint_ground(&mut buf, depth);
            assert_eq!(buf, board(depth), "{depth:?} lays no ground");
        }
        let night_text = Color::Rgb(0xc0, 0xca, 0xf5);
        let day_text = Color::Rgb(0x34, 0x3b, 0x58);
        let day_bright = Color::Rgb(0x1a, 0x1b, 0x26);
        for (depth, text, bold) in [
            (Palette::Night, night_text, night_text),
            (Palette::Day, day_text, day_bright),
        ] {
            let accent = depth.always_hue(Hue::Accent);
            let bar = depth.always_hue(Hue::Selection);
            let mut buf = board(depth);
            paint_ground(&mut buf, depth);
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
                    ("B", bold, Color::Reset),
                    ("T", bold, Color::Reset),
                    ("A", accent, Color::Reset),
                ],
                "{depth:?}: the ground fills the unhued fgs and the bold text, nothing else"
            );
        }
    }

    /// `COLORTERM` is read tolerating case and surrounding whitespace, and anything but the
    /// two 24-bit words, an unset variable included, gets the 16-colour render.
    #[test]
    fn detect_reads_colorterm() {
        use Palette::{Ansi, Night};
        let cases: [(Option<&[u8]>, Palette); 13] = [
            (Some(b"truecolor"), Night),
            (Some(b"24bit"), Night),
            (Some(b"TrueColor"), Night),
            (Some(b"  truecolor  "), Night),
            (Some(b" TrueColor "), Night),
            (Some(b"24BIT"), Night),
            (None, Ansi),
            (Some(b""), Ansi),
            (Some(b"256"), Ansi),
            (Some(b"xterm-256color"), Ansi),
            (Some(b"truecolour"), Ansi),
            (Some(b"24"), Ansi),
            // A non-UTF-8 value is lossily read and simply does not match.
            (Some(b"true\xffcolor"), Ansi),
        ];
        for (var, want) in cases {
            assert_eq!(
                detect(var.map(OsStr::from_bytes)),
                want,
                "COLORTERM={var:?}"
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

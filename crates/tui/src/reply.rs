//! What the terminal still owes top after its two start-up queries: the OSC 11 reply
//! (`ESC ] 11 ; <body>`, ended by BEL or `ESC \`) of a terminal that reports its background,
//! then the DA1 reply (`ESC [ ? <digits and ;> c`) every terminal sends, in that order. The
//! query reads both off stdin while its wait lasts; what comes later reaches crossterm's event
//! reader, which spells an OSC 11 reply as keys. [`Owed`] walks the same grammar from where the
//! query stopped, so the shell drops those keys as one sequence and the keymap never sees them.
//! No I/O and no crossterm here: bytes in, verdicts out.

/// The escape byte, which opens both replies and the ST that may end the OSC 11 one.
pub(crate) const ESC: u8 = 0x1b;

/// BEL, the other end of an OSC 11 reply.
pub(crate) const BEL: u8 = 0x07;

/// The two bytes that open an OSC 11 reply, which crossterm reads as one Alt+`]` key.
const OSC_OPENING: &[u8] = b"\x1b]";

/// The OSC 11 reply's introducer after its opening.
const OSC_INTRO: &[u8] = b"11;";

/// The longest OSC 11 body taken as a reply. `rgba:ffff/ffff/ffff/ffff` is 25 bytes; a longer
/// run of printable bytes is something else.
const BODY_MAX: u8 = 64;

/// The longest run of DA1 parameters taken as a reply. xterm's longest is under 20 bytes.
const PARAMS_MAX: u8 = 32;

/// Where the terminal's answers to top's start-up queries stand, read byte by byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Owed {
    /// How far into a reply the bytes read so far are.
    state: State,
    /// Whether the OSC 11 reply has been read whole, so a byte that breaks off the DA1 reply
    /// falls back to waiting for DA1 alone.
    osc_read: bool,
}

/// A step of the two replies' grammar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Nothing read: an OSC 11 reply or the DA1 reply may open.
    Start,
    /// `ESC` read before a reply: `]` opens the OSC 11 reply (until it has been read), `[` the
    /// DA1 reply.
    Esc,
    /// `ESC ]` and the first `n` bytes of `11;`.
    Intro(u8),
    /// Inside the OSC 11 reply's body, `n` bytes of it read.
    Body(u8),
    /// `ESC` inside the OSC 11 reply's body: `\` ends the reply.
    BodyEsc,
    /// The OSC 11 reply read; the DA1 reply still owed.
    AfterOsc,
    /// `ESC [` of the DA1 reply: `?` follows.
    DaCsi,
    /// `ESC [ ?` and `n` parameter bytes, digits and `;`; `c` ends the reply.
    DaParams(u8),
    /// The DA1 reply read: nothing is owed.
    Done,
}

impl Owed {
    /// A terminal just asked both queries, owing both replies.
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            state: State::Start,
            osc_read: false,
        }
    }

    /// A terminal never asked, which owes nothing.
    #[must_use]
    pub(crate) const fn nothing() -> Self {
        Self {
            state: State::Done,
            osc_read: false,
        }
    }

    /// Whether the DA1 reply has been read, after which the terminal owes nothing more.
    #[must_use]
    pub(crate) fn is_done(self) -> bool {
        self.state == State::Done
    }

    /// Advances past `byte` when it continues a reply, and says whether it did. A byte that
    /// does not leaves the state as it was.
    pub(crate) fn feed(&mut self, byte: u8) -> bool {
        let Some(next) = self.step(byte) else {
            return false;
        };
        self.state = next;
        if next == State::AfterOsc {
            self.osc_read = true;
        }
        true
    }

    /// The query's read of `byte`: a byte that breaks off a reply, such as a key typed while
    /// top waited, sends the walk back to the reply it was waiting for and is read again
    /// there, so the keys around the replies are skipped.
    pub(crate) fn read_skipping(&mut self, byte: u8) {
        if self.is_done() || self.feed(byte) {
            return;
        }
        self.state = self.anchor();
        self.feed(byte);
    }

    /// The event path's read of one key, given as the bytes crossterm made it of (none for a
    /// key no reply is made of, such as an arrow): `true` when the key is part of a late OSC 11
    /// reply, which the caller then drops. A key is taken whole or not at all. Nothing is
    /// taken before a reply's opening but the opening itself, Alt+`]`, so the user's own `Esc`
    /// is never eaten, and nothing once the OSC 11 reply has been read: a late DA1 reply
    /// comes whole, and crossterm reads it as no key. A key that breaks off an OSC 11 reply
    /// passes and the walk waits for a reply's opening again, which that key may be. Inside
    /// the body any printable key continues the reply, so one typed while the rest of a split
    /// reply is owed is taken as part of it.
    pub(crate) fn take_key(&mut self, bytes: &[u8]) -> bool {
        if self.continues(bytes) {
            return true;
        }
        if self.in_osc() {
            self.state = State::Start;
            return self.continues(bytes);
        }
        false
    }

    /// The state `byte` leads to from here, or `None` when it continues no reply.
    fn step(self, byte: u8) -> Option<State> {
        let next = match (self.state, byte) {
            (State::Start | State::AfterOsc, ESC) => State::Esc,
            (State::Esc, b']') if !self.osc_read => State::Intro(0),
            (State::Esc, b'[') => State::DaCsi,
            (State::Intro(n), _) if OSC_INTRO[usize::from(n)] == byte => {
                if usize::from(n) + 1 == OSC_INTRO.len() {
                    State::Body(0)
                } else {
                    State::Intro(n + 1)
                }
            }
            (State::Body(_), BEL) | (State::BodyEsc, b'\\') => State::AfterOsc,
            (State::Body(_), ESC) => State::BodyEsc,
            (State::Body(n), 0x20..=0x7e) if n < BODY_MAX => State::Body(n + 1),
            (State::DaCsi, b'?') => State::DaParams(0),
            (State::DaParams(n), b'0'..=b'9' | b';') if n < PARAMS_MAX => State::DaParams(n + 1),
            (State::DaParams(_), b'c') => State::Done,
            _ => return None,
        };
        Some(next)
    }

    /// The reply the walk is waiting for when a byte breaks one off: the DA1 reply once the
    /// OSC 11 reply has been read, either reply before.
    fn anchor(self) -> State {
        if self.osc_read {
            State::AfterOsc
        } else {
            State::Start
        }
    }

    /// Whether the walk is inside an OSC 11 reply, past its first byte.
    fn in_osc(self) -> bool {
        match self.state {
            State::Esc => !self.osc_read,
            State::Intro(_) | State::Body(_) | State::BodyEsc => true,
            State::Start | State::AfterOsc | State::DaCsi | State::DaParams(_) | State::Done => {
                false
            }
        }
    }

    /// Takes `bytes` when every one of them continues the reply from here: before any reply
    /// only the whole OSC 11 opening, and never once the OSC 11 reply is read.
    fn continues(&mut self, bytes: &[u8]) -> bool {
        let opens = match self.state {
            State::Start => bytes == OSC_OPENING,
            State::AfterOsc | State::Done => false,
            State::Esc
            | State::Intro(_)
            | State::Body(_)
            | State::BodyEsc
            | State::DaCsi
            | State::DaParams(_) => true,
        };
        let mut next = *self;
        if !opens || bytes.is_empty() || !bytes.iter().all(|&b| next.feed(b)) {
            return false;
        }
        *self = next;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::background_reply;

    /// `bytes` read by the query from a terminal just asked.
    fn read(bytes: &[u8]) -> Owed {
        let mut owed = Owed::new();
        for &b in bytes {
            owed.read_skipping(b);
        }
        owed
    }

    /// The DA1 reply xterm sends, as a VT220 with colour.
    const DA1: &[u8] = b"\x1b[?62;22c";

    #[test]
    fn owed_reads_a_reply_then_device_attributes() {
        for osc in [
            &b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\"[..],
            b"\x1b]11;rgb:0000/0000/0000\x07",
            b"\x1b]11;rgba:ffff/ffff/ffff/ffff\x07",
        ] {
            let mut owed = Owed::new();
            for (i, &b) in osc.iter().enumerate() {
                assert!(owed.feed(b), "byte {i} of {osc:?} continues the reply");
            }
            assert_eq!(owed.state, State::AfterOsc, "{osc:?} read whole");
            for &b in DA1 {
                assert!(owed.feed(b), "{b:?} continues DA1 after {osc:?}");
            }
            assert!(owed.is_done(), "DA1 after {osc:?} ends what is owed");
        }

        // A terminal without OSC 11 answers DA1 alone, and that is all it owes.
        assert!(read(DA1).is_done(), "DA1 alone");
        assert!(read(b"\x1b[?1;2c").is_done(), "a VT100's DA1");
        assert!(
            !Owed::new().is_done(),
            "a terminal just asked owes its replies"
        );
        assert!(
            Owed::nothing().is_done(),
            "a terminal never asked owes nothing"
        );

        // A body or a parameter run longer than any reply's is not one.
        let mut owed = read(b"\x1b]11;");
        for i in 0..BODY_MAX {
            assert!(owed.feed(b'f'), "body byte {i} fits");
        }
        assert!(!owed.feed(b'f'), "a body past {BODY_MAX} bytes is refused");
        let mut owed = read(b"\x1b[?");
        for i in 0..PARAMS_MAX {
            assert!(owed.feed(b'1'), "parameter byte {i} fits");
        }
        assert!(
            !owed.feed(b'1'),
            "a DA1 past {PARAMS_MAX} parameters is refused"
        );
        assert!(owed.feed(b'c'), "but its final byte still ends it");
    }

    #[test]
    fn owed_skips_keys_typed_around_the_replies() {
        let cases: [&[u8]; 5] = [
            b"jk\x1b]11;rgb:1/2/3\x1b\\x\x1b[?62;22c",
            b"\x1b]11;rgb:ffff/ffff/ffff\x07j\x1b[?62;22c",
            // An arrow typed first opens like DA1 and breaks off at its final byte.
            b"\x1b[A\x1b]11;rgb:0d0d/1111/1717\x1b\\\x1b[?62;22c",
            // An arrow between the replies does the same after the OSC 11 one.
            b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\\x1b[B\x1b[?62;22c",
            b"q\x1b[?1;2c",
        ];
        for bytes in cases {
            assert!(read(bytes).is_done(), "{bytes:?} ends with nothing owed");
        }
        // The query hands the bytes to the palette, whose parse finds the reply the walk read.
        assert_eq!(
            background_reply(cases[0]),
            Some(&b"rgb:1/2/3"[..]),
            "the palette reads the body the walk walked over"
        );
        assert_eq!(
            background_reply(cases[2]),
            Some(&b"rgb:0d0d/1111/1717"[..]),
            "past the arrow typed before it"
        );
        assert_eq!(
            background_reply(cases[4]),
            None,
            "no OSC 11 reply in DA1 alone"
        );

        // A reply cut off mid-body is still owed from where it stopped.
        let cut = read(b"j\x1b]11;rgb:ff");
        assert_eq!(
            cut.state,
            State::Body(6),
            "mid-body after the key before it"
        );
        assert_eq!(background_reply(b"j\x1b]11;rgb:ff"), None, "unterminated");
    }

    #[test]
    fn a_late_key_takes_only_what_the_reply_owes() {
        // Before any reply, a lone `Esc` is the user's; Alt+`]` opens the reply.
        let mut owed = Owed::new();
        assert!(!owed.take_key(&[ESC]), "a lone Esc passes");
        assert!(!owed.take_key(b"j"), "a plain key passes");
        assert!(!owed.take_key(b""), "an arrow passes");
        assert_eq!(owed, Owed::new(), "nothing taken");
        assert!(owed.take_key(b"\x1b]"), "Alt+] opens the reply");
        for k in [b"1", b"1", b";", b"r", b"g", b"b", b":", b"F", b"/"] {
            assert!(owed.take_key(k), "{k:?} continues it");
        }
        assert!(owed.take_key(b"\x1b\\"), "Alt+\\ ends it");
        assert_eq!(owed.state, State::AfterOsc, "the OSC 11 reply read");
        assert!(!owed.take_key(b"j"), "nothing is taken after it");
        assert!(!owed.take_key(b"\x1b]"), "not even another opening");

        // A key that breaks off the reply passes, and a reply after it is still taken.
        let mut owed = read(b"\x1b]11;rgb:ff");
        assert!(!owed.take_key(b""), "an arrow mid-body passes");
        assert_eq!(owed, Owed::new(), "and the walk waits for an opening again");
        assert!(!owed.take_key(b"f"), "so a stray body byte passes too");
        assert!(owed.take_key(b"\x1b]"), "a fresh reply opens");
        let mut owed = read(b"\x1b]1");
        assert!(
            owed.take_key(b"\x1b]"),
            "an opening breaks off an introducer and opens anew"
        );
        assert_eq!(owed.state, State::Intro(0), "at the introducer's start");

        // An ST split across reads comes as `Esc` then `\`, both taken inside the body.
        let mut owed = read(b"\x1b]11;rgb:ff");
        assert!(owed.take_key(&[ESC]), "the ST's ESC");
        assert!(owed.take_key(b"\\"), "the ST's backslash");
        assert_eq!(owed.state, State::AfterOsc, "the reply ends");

        // The tail of a DA1 reply whose head the query read comes as plain keys.
        let mut owed = read(b"\x1b]11;rgb:0/0/0\x07\x1b[?6");
        for k in [b"2", b";", b"2", b"2", b"c"] {
            assert!(owed.take_key(k), "{k:?} continues DA1");
        }
        assert!(owed.is_done(), "the DA1 reply ends what is owed");
        assert!(!owed.take_key(b"\x1b]"), "and nothing is taken after");
    }
}

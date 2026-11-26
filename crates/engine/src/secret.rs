//! The workspace's secret handling: its one constant-time compare, for the control wire's
//! TCP password and the webhook capability id, and the run's [`Mask`], which shows every
//! value a plugin struct's `secret` field holds as `***` in what a run writes (reference
//! §13.3).
//!
//! The compare has one owner, because a copy edited to short-circuit on the first differing
//! byte is a timing leak no authentication test catches.

use std::borrow::Cow;
use std::sync::{Arc, PoisonError, RwLock};

use afkd_lang::ir::Quote;
use afkd_lang::Secrets;

/// What a secret is shown as wherever a run writes it.
pub const MASKED: &str = "***";

/// The secrets a run shows as [`MASKED`]: each value a plugin struct's `secret` field held,
/// registered the moment afkd meets it, as a CI runner masks its secrets, with each form afkd
/// itself writes it in when that differs from the text: quoted for its place on a `$` line,
/// as the body of a JSON string a plugin is sent, and in its source form in a value afkd
/// shows.
/// Clones share one set, so a value a proc or a `parallel` branch registers is masked in
/// every line the run writes from then on; a run starts from a [`detached`](Self::detached)
/// copy of its trigger's, so what it registers ends with it. Its `Debug` prints how many
/// texts it masks, never one of them.
#[derive(Clone, Default)]
pub struct Mask {
    /// The texts masked, shared by every clone.
    held: Arc<RwLock<Secrets>>,
    /// What each text newly registered is told to, once: a run's secrets forwarded to the
    /// process that holds the real mask. Shared by every clone and carried over by
    /// [`detached`](Self::detached).
    hook: Option<Hook>,
}

/// What a forwarding [`Mask`] tells each text it newly registers to.
type Hook = Arc<dyn Fn(&str) + Send + Sync>;

impl Mask {
    /// A mask that masks as any does, and calls `hook` once with each text it newly registers
    /// through [`add`](Self::add) or [`extend`](Self::extend): one it did not already hold. The
    /// hook runs after the mask's lock is released, and is carried by its clones and its
    /// [`detached`](Self::detached) copies.
    #[must_use]
    pub fn forwarding(hook: Hook) -> Self {
        Self {
            held: Arc::default(),
            hook: Some(hook),
        }
    }

    /// Registers `text` and each form afkd writes it in; an empty text masks nothing, so it
    /// is never registered.
    pub fn add(&self, text: &str) {
        self.register([text]);
    }

    /// Registers each of `secrets`, as [`add`](Self::add) does.
    pub fn extend(&self, secrets: &Secrets) {
        if secrets.is_empty() {
            return;
        }
        self.register(secrets.iter());
    }

    /// Registers each non-empty one of `texts` with its forms, then tells the hook of each the
    /// mask did not already hold, in order, with the lock released. A text already held still
    /// has its forms registered, as it always did: it may have come in as another's form.
    fn register<'t>(&self, texts: impl IntoIterator<Item = &'t str>) {
        let mut new = Vec::new();
        {
            let mut held = self.held.write().unwrap_or_else(PoisonError::into_inner);
            for text in texts.into_iter().filter(|text| !text.is_empty()) {
                if !held.contains(text) {
                    new.push(text);
                }
                for form in forms(text) {
                    held.add(&form);
                }
            }
        }
        if let Some(hook) = &self.hook {
            for text in new {
                hook(text);
            }
        }
    }

    /// A mask holding what this one holds now, sharing nothing with it after: what a run
    /// masks with, so a secret one run registers is not its trigger's, nor the next run's. It
    /// forwards to the same hook, if this one does.
    #[must_use]
    pub fn detached(&self) -> Self {
        let held = self
            .held
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Self {
            held: Arc::new(RwLock::new(held)),
            hook: self.hook.clone(),
        }
    }

    /// The texts this mask holds now, each secret and each form of it afkd writes, as a set
    /// of their own: a copy, sharing nothing with the mask.
    #[must_use]
    pub fn held(&self) -> Secrets {
        self.held
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// How many texts it masks: each secret, and each form of it afkd writes that differs
    /// from it.
    #[must_use]
    pub fn len(&self) -> usize {
        self.held
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Whether it holds none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// `text` with every occurrence of every secret shown as [`MASKED`]; borrowed when it
    /// holds none.
    #[must_use]
    pub fn mask<'t>(&self, text: &'t str) -> Cow<'t, str> {
        match self.mask_bytes(text.as_bytes()) {
            Cow::Borrowed(_) => Cow::Borrowed(text),
            // A secret is text, and UTF-8 never matches a sequence inside another
            // character's, so each cut is at a character's edge.
            Cow::Owned(bytes) => Cow::Owned(
                String::from_utf8(bytes)
                    .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned()),
            ),
        }
    }

    /// `bytes`, a line that may not be UTF-8, with every occurrence of every secret shown as
    /// [`MASKED`]: each stretch that two secrets overlap in, or one repeats over, is one
    /// mask, so no part of either shows. Borrowed when it holds none.
    #[must_use]
    pub fn mask_bytes<'t>(&self, bytes: &'t [u8]) -> Cow<'t, [u8]> {
        let held = self.held.read().unwrap_or_else(PoisonError::into_inner);
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for secret in held.iter().map(str::as_bytes) {
            if secret.len() > bytes.len() {
                continue;
            }
            spans.extend(
                bytes
                    .windows(secret.len())
                    .enumerate()
                    .filter(|(_, window)| *window == secret)
                    .map(|(start, _)| (start, start + secret.len())),
            );
        }
        if spans.is_empty() {
            return Cow::Borrowed(bytes);
        }
        spans.sort_unstable();
        let mut masked = Vec::with_capacity(bytes.len());
        let mut at = 0;
        let mut spans = spans.into_iter().peekable();
        while let Some((start, mut end)) = spans.next() {
            while let Some(&(next, next_end)) = spans.peek() {
                if next > end {
                    break;
                }
                end = end.max(next_end);
                spans.next();
            }
            masked.extend_from_slice(&bytes[at..start]);
            masked.extend_from_slice(MASKED.as_bytes());
            at = end;
        }
        masked.extend_from_slice(&bytes[at..]);
        Cow::Owned(masked)
    }
}

impl std::fmt::Debug for Mask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mask")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

/// `text` and each form afkd writes it in: shell-quoted by `shell_quote` (each `'` as
/// `'\''`), which is also how a `$` line writes it inside `'…'`; as a `$` line writes it inside
/// `"…"` (`$`, backtick, `"` and `\` escaped); the body of the JSON string `serde_json` writes
/// (`"`, `\` and control characters escaped); and the body of its source form, `Value::Str`'s
/// `Display` (`"`, `\`, a newline, a tab and `#{` escaped). Each is the form's body without
/// its quotes, so it matches wherever that form is written.
fn forms(text: &str) -> Vec<String> {
    let shell = crate::command::shell_quote(text);
    let json = serde_json::Value::String(text.to_owned()).to_string();
    let source = afkd_lang::Value::Str(text.to_owned()).to_string();
    let mut forms = vec![text.to_owned()];
    let bodies = [shell, json, source].map(|quoted| quoted[1..quoted.len() - 1].to_owned());
    let double = crate::command::shell_quote_in(text, Quote::Double);
    for body in bodies.into_iter().chain([double]) {
        if !forms.contains(&body) {
            forms.push(body);
        }
    }
    forms
}

/// Constant-time byte-slice equality. A length mismatch returns at once, since the length
/// is not the secret; otherwise every byte is compared and the accumulator tested once.
#[must_use]
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mask_of(secrets: &[&str]) -> Mask {
        let mask = Mask::default();
        for secret in secrets {
            mask.add(secret);
        }
        mask
    }

    #[test]
    fn a_mask_shows_every_occurrence_of_every_secret_as_stars() {
        let mask = mask_of(&["lin_api_秘密0123", "tok-1"]);
        assert_eq!(
            mask.mask("using lin_api_秘密0123 and tok-1, then tok-1 again ✓"),
            "using *** and ***, then *** again ✓"
        );
        // A line without a secret is the line itself, not a copy.
        assert!(matches!(
            mask.mask("nothing to hide — 何も"),
            Cow::Borrowed(_)
        ));
        // A secret that holds another is masked whole, not in pieces.
        let nested = mask_of(&["abc", "abcdef"]);
        assert_eq!(nested.mask("x abcdef y abc z"), "x *** y *** z");
        // Two that overlap, or one that repeats over itself, are one stretch.
        let overlapping = mask_of(&["abc", "bcd"]);
        assert_eq!(overlapping.mask("[abcd]"), "[***]");
        assert_eq!(mask_of(&["aa"]).mask("baaab"), "b***b");
        assert_eq!(mask_of(&["秘密"]).mask("秘密秘密"), "***");
    }

    #[test]
    fn an_empty_secret_is_never_registered_and_an_empty_mask_masks_nothing() {
        let mask = mask_of(&["", ""]);
        assert!(mask.is_empty(), "{mask:?}");
        assert_eq!(mask.mask("a line"), "a line");
        let mut secrets = Secrets::default();
        secrets.add("");
        secrets.add("tok");
        mask.extend(&secrets);
        assert_eq!(mask.len(), 1);
        // Its Debug tells how many, never which.
        assert!(!format!("{mask:?}").contains("tok"), "{mask:?}");
    }

    /// A forwarding mask tells its hook each text it newly registers once, in order: a text
    /// it already held, and an empty one, are not told again. It masks locally as any mask
    /// does, and a clone and a detached copy forward too.
    #[test]
    fn a_forwarding_mask_tells_its_hook_each_new_text_once_and_still_masks() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let mask = {
            let seen = Arc::clone(&seen);
            Mask::forwarding(Arc::new(move |text: &str| {
                seen.lock().unwrap().push(text.to_owned());
            }))
        };
        let told = || seen.lock().unwrap().clone();

        mask.add("lin_api_秘密0123");
        mask.add("lin_api_秘密0123");
        mask.add("");
        assert_eq!(told(), ["lin_api_秘密0123"]);

        let mut secrets = Secrets::default();
        secrets.add("lin_api_秘密0123");
        secrets.add("tök-é");
        secrets.add("");
        mask.extend(&secrets);
        assert_eq!(told(), ["lin_api_秘密0123", "tök-é"]);

        assert_eq!(
            mask.mask("a lin_api_秘密0123 and tök-é"),
            "a *** and ***",
            "forwarding left the local mask bare"
        );

        let clone = mask.clone();
        clone.add("clône-1");
        let detached = mask.detached();
        detached.add("détaché-2");
        assert_eq!(
            told(),
            ["lin_api_秘密0123", "tök-é", "clône-1", "détaché-2"]
        );
        // The detached copy masks what it held and what it was given, and the mask it came
        // from has not heard of the second.
        assert_eq!(detached.mask("tök-é détaché-2"), "*** ***");
        assert_eq!(mask.mask("détaché-2"), "détaché-2");
        // A clone shares the set, so a text it already registered is not told twice.
        assert_eq!(clone.mask("clône-1"), "***");
        clone.add("clône-1");
        assert_eq!(told().len(), 4);
    }

    #[test]
    fn a_line_that_is_not_utf8_is_masked_byte_for_byte() {
        let mask = mask_of(&["tok-ü"]);
        let line = [b"\xff\xfe a ".as_slice(), "tok-ü".as_bytes(), b" \x80\n"].concat();
        assert_eq!(
            mask.mask_bytes(&line).as_ref(),
            [b"\xff\xfe a ".as_slice(), b"***", b" \x80\n"].concat()
        );
    }

    #[test]
    fn a_secret_is_masked_in_every_form_afkd_writes_it_in() {
        // A credential holding `'`, `"` and `\` reaches a line as it is, quoted for its place on
        // a `$` line (each `'` as `'\''`, or inside `"…"` its `"` and `\` escaped), as the body
        // of a JSON string a plugin is sent and echoes, and in its source form in a value afkd
        // shows: each form is masked whole.
        let secret = r#"pa'ss"wo\rd-秘密"#;
        let mask = mask_of(&[secret]);
        assert_eq!(mask.mask(r#"raw pa'ss"wo\rd-秘密 ok"#), "raw *** ok");
        assert_eq!(
            mask.mask(r#"run_cmd: echo 'pa'\''ss"wo\rd-秘密' done"#),
            "run_cmd: echo '***' done"
        );
        assert_eq!(
            mask.mask(r#"run_cmd: echo "pa'ss\"wo\\rd-秘密 done""#),
            r#"run_cmd: echo "*** done""#
        );
        let json = serde_json::json!({ "token": secret }).to_string();
        assert_eq!(mask.mask(&json), r#"{"token":"***"}"#);
        let source = afkd_lang::Value::Str(secret.to_owned()).to_string();
        assert_eq!(mask.mask(&format!("found {source}")), r#"found "***""#);
        // The source form writes a `#{` as `##{`, and JSON a control character escaped.
        let odd = mask_of(&["tok#{x}\u{1}\ty"]);
        let shown = afkd_lang::Value::Str("tok#{x}\u{1}\ty".to_owned()).to_string();
        assert_eq!(odd.mask(&shown), r#""***""#, "{shown}");
        let sent = serde_json::json!("tok#{x}\u{1}\ty").to_string();
        assert_eq!(odd.mask(&sent), r#""***""#, "{sent}");
        // A text no form of which differs is one entry; its Debug still names none.
        assert_eq!(mask_of(&["plain-秘密"]).len(), 1);
        assert!(!format!("{mask:?}").contains("wo"), "{mask:?}");
    }

    #[test]
    fn a_detached_copy_holds_what_its_source_held_and_shares_nothing_after() {
        let base = mask_of(&["tok-base"]);
        let run = base.detached();
        let branch = run.clone();
        branch.add("tok-run");
        assert_eq!(run.mask("tok-base tok-run"), "*** ***");
        assert_eq!(base.mask("tok-base tok-run"), "*** tok-run");
        base.add("tok-later");
        assert_eq!(run.mask("tok-later"), "tok-later");
    }

    #[test]
    fn clones_share_what_is_registered_later() {
        let mask = Mask::default();
        let branch = mask.clone();
        branch.add("tok-late");
        assert_eq!(mask.mask("saw tok-late"), "saw ***");
    }

    #[test]
    fn ct_eq_matches_only_equal_slices() {
        // Equal iff same length and same bytes. The union of what both callers'
        // copies asserted before they collapsed into this one: a byte differing at
        // the end, a byte differing only by case, both length-mismatch directions,
        // empty against non-empty, and empty against empty.
        assert!(ct_eq(b"hunter2", b"hunter2"));
        assert!(!ct_eq(b"hunter2", b"hunter3"));
        assert!(!ct_eq(b"secret", b"secreT"));
        assert!(!ct_eq(b"hunter2", b"hunter"), "candidate shorter");
        assert!(!ct_eq(b"hunter", b"hunter2"), "candidate longer");
        assert!(!ct_eq(b"", b"x"));
        assert!(!ct_eq(b"x", b""));
        assert!(ct_eq(b"", b""));

        // The compare is over raw bytes, not text: a multi-byte UTF-8 secret that
        // differs in one continuation byte must not match, and a long secret that
        // differs only in its final byte must not match either — the case a
        // short-circuiting rewrite would still get right on value but wrong on
        // timing, so here it is the value that pins the loop's full traversal.
        let secret = "påsswörd–ünicode".as_bytes();
        assert!(ct_eq(secret, "påsswörd–ünicode".as_bytes()));
        assert!(!ct_eq(secret, "påssword–ünicode".as_bytes()));
        // Same character count, different byte length: the length gate rejects it.
        assert!(!ct_eq(secret, "passwrd-unicode".as_bytes()));

        let long: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let mut tail_differs = long.clone();
        let last = long.len() - 1;
        tail_differs[last] ^= 0x01;
        assert!(ct_eq(&long, &long));
        assert!(!ct_eq(&long, &tail_differs));
    }
}

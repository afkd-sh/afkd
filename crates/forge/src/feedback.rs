//! The **feedback section**: how a claimed unit's human comments read in its brief —
//! one attributed paragraph per speaker, oldest-first.
//!
//! Nothing here reaches the network or the clock: the items arrive already filtered and
//! ordered by whoever collected them.

/// One piece of human feedback delivered to the brief: the commenter's name
/// alongside what they said. The forges each parse an author at the filter site
/// (`login` / `username`) and used to discard it, leaving the agent an
/// undifferentiated stream; carrying it here is what lets a brief read as a thread
/// with speakers. `author` is a display handle, not an identity key — nothing
/// routes or gates on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedbackItem {
    /// Who said it, as the upstream names them.
    pub author: String,
    /// What they said, verbatim.
    pub body: String,
}

/// An empty slice renders `""`, so a brief with no new comments is byte-identical
/// to one written before attribution existed.
pub fn render_feedback_section(heading: &str, items: &[FeedbackItem]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let mut s = format!("\n\n## {heading}\n");
    for item in items {
        s.push('\n');
        s.push_str(&format!("**{}:** {}", item.author, item.body.trim_end()));
        s.push('\n');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(author: &str, body: &str) -> FeedbackItem {
        FeedbackItem {
            author: author.to_string(),
            body: body.to_string(),
        }
    }

    // --- The section renderer ---

    /// An empty delta renders nothing at all — not a bare heading — so a brief
    /// claimed mid-race stays byte-identical to its pre-attribution shape.
    #[test]
    fn an_empty_delta_renders_no_section() {
        assert_eq!(render_feedback_section("New feedback", &[]), "");
    }

    /// Two speakers in a disagreeing thread: each line is attributed, and the slice
    /// order (oldest-first, as the vendors sort it) is the rendered order.
    #[test]
    fn two_commenters_each_get_their_own_attributed_line() {
        let s = render_feedback_section(
            "New feedback",
            &[
                item("alice", "this breaks the retry path when the token expires"),
                item(
                    "bob",
                    "disagree, the retry path already handles that — see #412",
                ),
            ],
        );
        assert_eq!(
            s,
            "\n\n## New feedback\n\
             \n**alice:** this breaks the retry path when the token expires\n\
             \n**bob:** disagree, the retry path already handles that — see #412\n"
        );
    }

    /// The inputs that actually break a formatter: a multi-line body (whose interior
    /// newlines must survive), trailing whitespace (normalized to exactly one blank
    /// line between paragraphs), wide CJK + emoji, a body that itself contains `**`
    /// so the prefix is not confusable with the body's own markup, and an author
    /// whose handle is not ASCII.
    #[test]
    fn adversarial_bodies_keep_their_shape_and_gain_only_the_prefix() {
        let s = render_feedback_section(
            "New comments",
            &[
                item(
                    "alice",
                    "first line\nsecond line\n\nthird after a gap   \n\n\n",
                ),
                item(
                    "陳大文",
                    "看起来不对 🚨 — the **bold** claim in §2 is wrong",
                ),
                item("bob", ""),
            ],
        );
        assert_eq!(
            s,
            "\n\n## New comments\n\
             \n**alice:** first line\nsecond line\n\nthird after a gap\n\
             \n**陳大文:** 看起来不对 🚨 — the **bold** claim in §2 is wrong\n\
             \n**bob:** \n"
        );
        // The interior blank line is the body's own; it is not swallowed.
        assert!(s.contains("second line\n\nthird after a gap"), "{s}");
    }
}

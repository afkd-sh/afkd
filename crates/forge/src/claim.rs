//! The **claim decision**: the race-safe way two afkd instances agree on which of
//! them owns a shared unit, as pure functions over the markers they both read.
//!
//! The scheme is one sentence — write a marker into the unit's append-only comment
//! log, wait [`CLAIM_SETTLE`] so a rival's marker has time to become visible, re-read
//! the log, and win iff a *pure function of that shared list* names you — and its
//! whole safety argument is that both contenders compute the same answer from the
//! same list. That argument does not mention a vendor, so the decision lives here
//! once rather than once per trigger, where a forge asking the weaker question "am I
//! assigned, and is nobody else?" off an already-stale read can double-claim or
//! cancel its rival out.
//!
//! The vendors map their own comment type into [`ClaimMarker`], exactly as they
//! already map them into [`FeedbackItem`](crate::FeedbackItem). Nothing here reaches
//! the network or the clock: a [`SystemTime`] arrives already decoded from the wire,
//! and liveness is measured against our own marker's post time, never a local one.

use std::time::{Duration, SystemTime};

/// Marker prefix on a claim comment (the lightweight lock).
pub const CLAIM_MARKER: &str = "[afkd-claim]";

/// A claim's lifetime, measured from its **last renewal** — after it, the claim is
/// stale and no longer keeps a rival out. Not a DSL knob:
/// one number every vendor claims under, so no board can be half-locked.
///
/// It no longer bounds a *live* run: the fire holding a claim renews it every
/// [`CLAIM_RENEW`] for as long as it runs, so this only says how long a **dead**
/// run's marker keeps others out.
pub const CLAIM_LIFETIME: Duration = Duration::from_secs(3600);

/// How often a fire re-asserts the claim it holds, so a rival reads it as still
/// live however long the run takes. Twelve missed renewals before a claim whose
/// holder has stopped renewing reads as dead ([`CLAIM_LIFETIME`]) — wide enough
/// that a flaky forge or a slow round-trip cannot age out a claim somebody is
/// actively working under.
pub const CLAIM_RENEW: Duration = Duration::from_secs(300);

/// The settle period waited after posting a claim before re-reading, so a rival's
/// concurrently-posted marker is visible in the read the winner is computed from.
pub const CLAIM_SETTLE: Duration = Duration::from_secs(1);

/// One comment as the claim decision sees it: the identity ties are broken on, the
/// two times the order and the age are measured with, and the text the marker
/// predicate reads. `Id` is the vendor's own comment-id type — a Trello ObjectId
/// `String`, a forge's `u64` — and its [`Ord`] is what makes `(posted_at, id)` a
/// total order (see [`won_claim`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimMarker<Id> {
    /// The comment's vendor id, unique within the unit's log.
    pub id: Id,
    /// When the vendor says the comment was posted — the **order** half: an edit
    /// must never reshuffle who spoke first.
    pub posted_at: SystemTime,
    /// The last moment the *vendor itself* reports this comment as touched — the
    /// **liveness** half, which a fire holding the claim moves forward every
    /// [`CLAIM_RENEW`] for as long as it runs. Equal to
    /// [`posted_at`](Self::posted_at) for a marker nobody has renewed, which is
    /// exactly the pre-renewal rule. The `created_at`/`updated_at` split every
    /// vendor already decodes ([`IssueComment`](crate::IssueComment)).
    pub renewed_at: SystemTime,
    /// The comment's text, verbatim.
    pub text: String,
}

/// The text of a claim comment carrying `owner`'s identity.
pub fn claim_text(owner: &str) -> String {
    format!("{CLAIM_MARKER} owner={owner}")
}

/// The text of a claim comment's `renewal`th **renewal** — still a claim
/// ([`is_claim`]), and still carrying `owner`.
///
/// The counter is in the body deliberately: a vendor asked to edit a comment to
/// the text it already holds is entitled to leave its last-touched stamp where it
/// was, and that stamp is the whole liveness signal. A body that changes every
/// renewal cannot be optimized away.
pub fn claim_renewal_text(owner: &str, renewal: u64) -> String {
    format!("{CLAIM_MARKER} owner={owner} renewal={renewal}")
}

/// Whether a comment's text is a claim comment.
pub fn is_claim(text: &str) -> bool {
    text.trim_start().starts_with(CLAIM_MARKER)
}

/// Whether our claim is the unique minimum among still-live claims under the
/// total order `(posted_at, id)`.
///
/// Post times are commonly coarser than the rate claims are posted at (Trello's are
/// second-granular, recovered from the ObjectId prefix), so two claims posted in the
/// same second carry *equal* `posted_at`. Ordering on `posted_at` alone is not a
/// total order: with equality each contender sees the other as "at or before" and
/// both back off, so the unit is never claimed (the same-second livelock this rule
/// fixed at Trello). We instead break ties by the unique comment id, giving a total
/// order both processes — reading the same comment set — compute identically and so
/// agree on exactly one winner. The order is the id type's own [`Ord`], not a string
/// compare: a forge's ids are numeric, and lexically `"10" < "9"`, so a stringly
/// order would hand two contenders different answers.
///
/// Liveness is judged relative to our own claim's post time `t0` (no shared clock
/// is trusted), and off the **renewal** rather than the post: a *different* claim
/// `c` is a threat iff it is strictly earlier in the order —
/// `c.posted_at < t0 || (c.posted_at == t0 && c.id < my_id)` — *and* its last
/// renewal is no more than `lifetime` before `t0`. The two times answer two
/// questions: an edit must not reshuffle who spoke first, but it *is* what says the
/// holder is still alive, so a rival whose fire has been renewing for eight hours
/// still keeps us out. A renewal at or after `t0` — `duration_since` gives `Err` —
/// reads live, not stale: a rival renewing while we were posting is precisely the
/// case we must lose. A same-second rival has age 0 (live); the smaller id wins it.
/// We win iff nothing threatens.
///
/// `markers` is the vendor's *whole* mapped comment list: the claim filter lives
/// here, welded to the decision, so no vendor can filter differently.
pub fn won_claim<Id: Ord>(markers: &[ClaimMarker<Id>], my_id: &Id, lifetime: Duration) -> bool {
    let claims: Vec<&ClaimMarker<Id>> = markers.iter().filter(|m| is_claim(&m.text)).collect();
    let Some(mine) = claims.iter().find(|m| m.id == *my_id) else {
        return false;
    };
    let t0 = mine.posted_at;
    !claims.iter().any(|m| {
        let earlier_in_order = m.posted_at < t0 || (m.posted_at == t0 && m.id < *my_id);
        let stale = t0
            .duration_since(m.renewed_at)
            .is_ok_and(|age| age > lifetime);
        m.id != *my_id && earlier_in_order && !stale
    })
}

/// The claim-journal key for a forge unit's in-flight claim (ADR-0059):
/// `<location>#<number>#<marker-id>` — the unit's own coordinate (the repo/project
/// path and the issue/PR number) plus the claim marker's comment id, which the
/// reaper needs to delete a crashed run's marker.
///
/// Built and parsed here, beside the decision the marker id comes from, so the
/// three forge vendors cannot spell the shape differently.
pub fn claim_key(location: &str, number: u64, marker_id: u64) -> String {
    format!("{location}#{number}#{marker_id}")
}

/// Split a [`claim_key`] back into its `(location, number, marker_id)`. `None` when
/// the key is not that shape — no `#`, an empty location, or a non-numeric tail —
/// including the plain `<location>#<number>` a vendor's key had before it carried a
/// marker (per ADR-0069 such a key is not migrated: it names nothing releasable).
///
/// The marker id comes off the *last* `#` and the head goes through
/// [`split_unit_key`](afkd_engine::claimjournal::split_unit_key), which takes the
/// number off the last `#` of what remains — so a location with a `#` in it is not
/// a shape either side has to reason about.
pub fn split_claim_key(key: &str) -> Option<(&str, u64, u64)> {
    let (head, marker_id) = key.rsplit_once('#')?;
    let marker_id: u64 = marker_id.parse().ok()?;
    let (location, number) = afkd_engine::claimjournal::split_unit_key(head)?;
    Some((location, number, marker_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Debug;
    use std::time::UNIX_EPOCH;

    /// A marker posted `secs` after the epoch — decades from any wall clock, so an
    /// implementation that consulted `SystemTime::now()` would judge every fixture
    /// aged out and fail the "an earlier live claim beats us" cases. Unrenewed
    /// (`renewed_at == posted_at`), which is the pre-renewal shape every case below
    /// the new ones is written against.
    fn marker<Id>(id: Id, text: &str, secs: u64) -> ClaimMarker<Id> {
        ClaimMarker {
            id,
            posted_at: UNIX_EPOCH + Duration::from_secs(secs),
            renewed_at: UNIX_EPOCH + Duration::from_secs(secs),
            text: text.into(),
        }
    }

    /// A claim marker posted `secs` after the epoch, by `owner`.
    fn claim<Id>(id: Id, owner: &str, secs: u64) -> ClaimMarker<Id> {
        marker(id, &claim_text(owner), secs)
    }

    /// A claim marker posted `posted` after the epoch and last **renewed** at
    /// `renewed` — the shape a fire that has outlived its claim's lifetime leaves
    /// on the unit it is still working.
    fn claim_renewed<Id>(id: Id, owner: &str, posted: u64, renewed: u64) -> ClaimMarker<Id> {
        ClaimMarker {
            renewed_at: UNIX_EPOCH + Duration::from_secs(renewed),
            ..claim(id, owner, posted)
        }
    }

    /// Build one claim per id, **all posted in the same second**, assert exactly one
    /// of the contenders judges itself the winner, and return that winner's id. Both
    /// id-type instantiations run through this one fixture, so the two surfaces
    /// cannot drift into two hand-written expectations.
    fn sole_winner<Id: Ord + Clone + Debug>(ids: &[Id]) -> Id {
        let claims: Vec<ClaimMarker<Id>> = ids
            .iter()
            .map(|id| claim(id.clone(), "inst", 100))
            .collect();
        let winners: Vec<Id> = ids
            .iter()
            .filter(|id| won_claim(&claims, id, CLAIM_LIFETIME))
            .cloned()
            .collect();
        assert_eq!(winners.len(), 1, "exactly one winner among {ids:?}");
        winners[0].clone()
    }

    #[test]
    fn claim_text_carries_the_marker_and_owner() {
        assert_eq!(claim_text("me"), "[afkd-claim] owner=me");
        // The owner is a vendor identity handed through verbatim — a Trello ObjectId,
        // a forge login with punctuation, a display name with non-ASCII in it.
        assert_eq!(
            claim_text("6a7f118d0000000000000045"),
            "[afkd-claim] owner=6a7f118d0000000000000045"
        );
        assert_eq!(
            claim_text("björn-öst[bot]"),
            "[afkd-claim] owner=björn-öst[bot]"
        );
        // Whatever it says, it is recognized as a claim again.
        for owner in ["me", "björn-öst[bot]", ""] {
            assert!(is_claim(&claim_text(owner)), "round-trips for {owner:?}");
        }
    }

    #[test]
    fn is_claim_ignores_leading_space_and_other_markers() {
        // A vendor's renderer may indent or newline-prefix the body; the marker still
        // leads the text.
        assert!(is_claim("[afkd-claim] owner=me"));
        assert!(is_claim("   [afkd-claim] owner=me"));
        assert!(is_claim("\n\n[afkd-claim] owner=me"));
        // afkd's *other* bookkeeping markers are not claims, nor is human prose that
        // merely mentions one, nor an empty body.
        assert!(!is_claim("[afkd-ran] upto=1970-01-01T00:01:40Z"));
        assert!(!is_claim("[afkd-attempt] 2/3: agent exited 1"));
        assert!(!is_claim(
            "seen a stray [afkd-claim] on this card — whose is it?"
        ));
        assert!(!is_claim(""));
        assert!(!is_claim("   \n "));
    }

    #[test]
    fn non_claim_markers_never_threaten() {
        // An earlier `[afkd-ran]`, an earlier multi-line human comment quoting the
        // marker, and an earlier attempt marker all sit before ours in the log and
        // none of them is a claim, so we still win. The predicate is inside the
        // decision: a vendor cannot filter its way to a different answer.
        let markers = [
            marker("a", "[afkd-ran] upto=1970-01-01T00:00:10Z", 10),
            marker(
                "b",
                "looks stuck?\n\n> [afkd-claim] owner=other\n\nwhose claim is that?",
                20,
            ),
            marker("c", "[afkd-attempt] 1/3: agent exited 1", 30),
            claim("mine", "me", 100),
        ];
        assert!(won_claim(&markers, &"mine", CLAIM_LIFETIME));
    }

    #[test]
    fn won_claim_when_sole_live_and_earliest() {
        let mine = claim("mine", "me", 100);
        // Sole claim.
        assert!(won_claim(
            std::slice::from_ref(&mine),
            &"mine",
            CLAIM_LIFETIME
        ));
        // A later rival does not beat us.
        let later = claim("r", "rival", 200);
        assert!(won_claim(&[mine.clone(), later], &"mine", CLAIM_LIFETIME));
        // A marker list we are not in at all is not a win (the read lost our claim).
        assert!(!won_claim(&[mine], &"other", CLAIM_LIFETIME));
    }

    #[test]
    fn loses_claim_to_an_earlier_still_live_claim() {
        let earlier = claim("r", "rival", 50);
        let mine = claim("mine", "me", 100);
        assert!(!won_claim(&[earlier, mine], &"mine", CLAIM_LIFETIME));
    }

    #[test]
    fn earlier_claim_past_its_lifetime_does_not_block() {
        // Rival posted 2h before ours: aged out, so we win.
        let stale = claim("r", "rival", 100);
        let mine = claim("mine", "me", 100 + 7200);
        assert!(won_claim(&[stale, mine], &"mine", CLAIM_LIFETIME));
    }

    #[test]
    fn rival_exactly_at_the_lifetime_boundary_still_threatens() {
        // Age == lifetime is still live (`<=`); one second older is not.
        let base = 100_000;
        let mine = claim("mine", "me", base);
        let boundary = claim("r", "rival", base - CLAIM_LIFETIME.as_secs());
        assert!(!won_claim(
            &[boundary, mine.clone()],
            &"mine",
            CLAIM_LIFETIME
        ));
        let past = claim("r", "rival", base - CLAIM_LIFETIME.as_secs() - 1);
        assert!(won_claim(&[past, mine], &"mine", CLAIM_LIFETIME));
    }

    // Regression: two fires worked one issue and each opened a pull request. The
    // rival's marker was 68 minutes old — past `CLAIM_LIFETIME` — so it read as
    // stale and the second fire judged itself the winner of a unit somebody was
    // actively holding. Liveness is the *renewal*, not the post.

    #[test]
    fn a_renewed_rival_blocks_us_however_old_it_is() {
        // A rival posted ten hours before us, still renewing a minute ago: its
        // holder is alive and we must lose.
        let base = 100_000;
        let mine = claim("mine", "me", base);
        let held = claim_renewed("r", "rival", base - 36_000, base - 60);
        assert!(!won_claim(&[held, mine.clone()], &"mine", CLAIM_LIFETIME));
        // …and the same rival, having stopped renewing an hour and a second ago, is
        // dead and does not: it is the renewal that decides, not the age.
        let dropped = claim_renewed(
            "r",
            "rival",
            base - 36_000,
            base - CLAIM_LIFETIME.as_secs() - 1,
        );
        assert!(won_claim(&[dropped, mine.clone()], &"mine", CLAIM_LIFETIME));
        // A rival renewing *while we were posting* stamps its marker at or after our
        // own post time, so the age subtraction underflows. That is the live case,
        // not the stale one — the race we must lose.
        let concurrent = claim_renewed("r", "rival", base - 36_000, base + 1);
        assert!(!won_claim(&[concurrent, mine], &"mine", CLAIM_LIFETIME));
    }

    #[test]
    fn renewal_text_is_still_a_claim_and_changes_per_renewal() {
        assert_eq!(
            claim_renewal_text("me", 4),
            "[afkd-claim] owner=me renewal=4"
        );
        // The same vendor identities `claim_text` carries verbatim — a forge login
        // with punctuation and non-ASCII, a bare ObjectId, and the empty owner a
        // board that names nobody yields.
        for owner in ["me", "björn-öst[bot]", "6a7f118d0000000000000045", ""] {
            assert!(
                is_claim(&claim_renewal_text(owner, 1)),
                "a renewal is still a claim for {owner:?}"
            );
            // The body MUST move each renewal, or a vendor may leave the
            // last-touched stamp — the whole liveness signal — where it was.
            assert_ne!(
                claim_renewal_text(owner, 1),
                claim_renewal_text(owner, 2),
                "renewals differ for {owner:?}"
            );
            // And a renewal never reads as the first post, so the two are
            // distinguishable in a thread.
            assert_ne!(claim_renewal_text(owner, 1), claim_text(owner));
        }
    }

    #[test]
    fn later_markers_never_unseat_us() {
        // The deterministic shape of the property the vendors' proptests drive: ours
        // first, rivals at +1s, +1m, one second inside the lifetime, exactly at it,
        // and well past it. None of them is earlier in the order, so none threatens.
        let base = 10_000;
        let mut markers = vec![claim("mine".to_string(), "me", base)];
        for (i, dt) in [1, 60, 3599, 3600, 7200].iter().enumerate() {
            markers.push(claim(format!("r{i}"), "rival", base + dt));
        }
        assert!(won_claim(&markers, &"mine".to_string(), CLAIM_LIFETIME));
    }

    // Regression: two `afkd` instances racing for one unit processed it 0 times.
    // Post-times are second-granular, so claims landing in the same second had equal
    // `posted_at`; the old "at or before" rule made each see the other as a threat,
    // so BOTH backed off and deleted their claims — starvation. The `(posted_at, id)`
    // total order breaks the tie so exactly one wins.

    #[test]
    fn same_second_tie_is_broken_by_id_so_exactly_one_wins() {
        // Two claims with EQUAL posted_at, different ids: the smaller id wins, and
        // exactly one contender considers itself the winner — over a Trello-shaped
        // `String` id and a forge-shaped `u64` id alike.
        assert_eq!(sole_winner(&["aaa", "bbb"]), "aaa");
        assert_eq!(sole_winner(&[7u64, 9]), 7);
    }

    #[test]
    fn many_same_second_claims_yield_exactly_one_winner() {
        // N (>= 3) claims all posted in the same second: exactly one wins, and it is
        // the unique minimum id.
        assert_eq!(sole_winner(&["c", "a", "e", "b", "d"]), "a");
        assert_eq!(sole_winner(&[30u64, 9, 10, 200, 4]), 4);
    }

    // --- The journal key ---

    #[test]
    fn claim_key_round_trips_through_split() {
        // The real shapes: an `owner/name` repo, a nested GitLab-style group path,
        // and a large marker id.
        for (location, number, marker) in [
            ("acme/widgets", 7u64, 4242u64),
            ("acme/tools/widgets", 412, 1_000_001),
            ("a", 0, 0),
        ] {
            let key = claim_key(location, number, marker);
            assert_eq!(split_claim_key(&key), Some((location, number, marker)));
        }
        assert_eq!(claim_key("acme/widgets", 7, 4242), "acme/widgets#7#4242");
    }

    #[test]
    fn split_claim_key_rejects_every_other_shape() {
        for key in [
            // No `#` at all, and the bare location.
            "garbage",
            "acme/widgets",
            // The pre-marker two-part key: not migrated, so it names nothing
            // releasable (ADR-0069).
            "acme/widgets#7",
            // An empty location half.
            "#7#4242",
            // A non-numeric number or marker id.
            "acme/widgets#seven#4242",
            "acme/widgets#7#claim",
            // A Trello-shaped key, whose ObjectId tail is not a `u64`.
            "6a7f118d0000000000000045#6a7f118d0000000000000046",
            "",
        ] {
            assert_eq!(split_claim_key(key), None, "{key:?} is not a claim key");
        }
    }

    #[test]
    fn numeric_ids_are_ordered_numerically_not_lexically() {
        // The same id set spelled both ways. As numbers 9 is the minimum; as strings
        // "10" is. A `u64` instantiation that degraded to a string compare would hand
        // the win to "10" here and fail outright.
        assert_eq!(sole_winner(&[9u64, 10, 100]), 9);
        assert_eq!(sole_winner(&["9", "10", "100"]), "10");
    }
}

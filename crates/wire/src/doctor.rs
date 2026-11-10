//! The readiness report as the document `afkd @host doctor` reads off a daemon's wire.
//! [`ReadinessReport`] lives in serde-free `afkd-system`, so it crosses through the
//! [`WireFinding`] mirror here.

use afkd_system::{ProbeFinding, ProbeOutcome, ReadinessReport};
use serde::{Deserialize, Serialize};

/// The report as the JSON document [`Meta::Doctor`](crate::proto::Meta::Doctor) carries: an object,
/// so a later field has somewhere to land. A failed serialization degrades to the empty document.
#[must_use]
pub fn to_document(report: &ReadinessReport) -> String {
    let document = Document {
        findings: report.findings.iter().map(WireFinding::from).collect(),
    };
    serde_json::to_string(&document).unwrap_or_else(|_| String::from(r#"{"findings":[]}"#))
}

/// Reads a served document back into a report, a garbled one degrading to the empty report.
#[must_use]
pub fn from_document(json: &str) -> ReadinessReport {
    let findings = serde_json::from_str::<Document>(json)
        .map(|document| document.findings.iter().map(ProbeFinding::from).collect())
        .unwrap_or_default();
    ReadinessReport { findings }
}

/// The wire document's envelope.
#[derive(Serialize, Deserialize)]
struct Document {
    findings: Vec<WireFinding>,
}

/// The wire mirror of one [`ProbeFinding`], field for field.
#[derive(Serialize, Deserialize)]
struct WireFinding {
    label: String,
    /// Omitted when absent, so an executable row's document keeps its shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    outcome: WireOutcome,
    reason: String,
}

/// The wire mirror of [`ProbeOutcome`]. An unrecognised tag folds to
/// [`Indeterminate`](ProbeOutcome::Indeterminate), which fails the gate, so a newer daemon's
/// new verdict can never read as "ready".
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireOutcome {
    Ready,
    NotReady,
    Indeterminate,
    #[serde(other)]
    Unknown,
}

impl From<&ProbeFinding> for WireFinding {
    fn from(finding: &ProbeFinding) -> Self {
        Self {
            label: finding.label.clone(),
            target: finding.target.clone(),
            outcome: match finding.outcome {
                ProbeOutcome::Ready => WireOutcome::Ready,
                ProbeOutcome::NotReady => WireOutcome::NotReady,
                ProbeOutcome::Indeterminate => WireOutcome::Indeterminate,
            },
            reason: finding.reason.clone(),
        }
    }
}

impl From<&WireFinding> for ProbeFinding {
    fn from(finding: &WireFinding) -> Self {
        Self {
            label: finding.label.clone(),
            target: finding.target.clone(),
            outcome: match finding.outcome {
                WireOutcome::Ready => ProbeOutcome::Ready,
                WireOutcome::NotReady => ProbeOutcome::NotReady,
                WireOutcome::Indeterminate | WireOutcome::Unknown => ProbeOutcome::Indeterminate,
            },
            reason: finding.reason.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::readiness_fixture;

    #[test]
    fn every_field_of_a_report_survives_the_round_trip() {
        // Field-level fidelity over the shared adversarial fixture: all three outcomes, a
        // targeted row beside an untargeted one, a unicode/multi-line reason, a long label,
        // and an empty-report case. The e2e's single live config cannot cover this — it
        // probes whatever the host declares — so the wire's own losses are pinned here.
        let report = readiness_fixture();
        assert_eq!(
            from_document(&to_document(&report)),
            report,
            "the document is lossless"
        );
        let document = to_document(&report);
        assert!(
            !document.contains('\n'),
            "the wire spelling is compact: {document}"
        );
        // `skip_serializing_if` keeps an executable row's document the shape it always was:
        // a `"target":null` would be a silently wider frame on every row the common case
        // produces.
        assert!(
            !document.contains(r#""target":null"#),
            "an untargeted row omits its target: {document}"
        );
        assert!(
            document.contains(r#""target":"#),
            "the fixture has a targeted row"
        );
        assert_eq!(
            to_document(&ReadinessReport {
                findings: Vec::new()
            }),
            r#"{"findings":[]}"#,
            "an empty report is the empty document, not a null"
        );
        assert_eq!(
            from_document(r#"{"findings":[]}"#),
            ReadinessReport {
                findings: Vec::new()
            },
            "…and reads back as the vacuously-ready report"
        );
    }

    #[test]
    fn an_unknown_outcome_reads_as_indeterminate_and_fails_the_gate() {
        // §3 skew, fail-closed: a newer daemon's verdict this build has no name for must never
        // read as "ready". It decodes to indeterminate, which is what the gate counts as a
        // failure — so `afkd @host doctor` exits 3 rather than certifying what it could not
        // understand.
        let report = from_document(
            r#"{"findings":[{"label":"quantum","outcome":"entangled","reason":"a later verdict"}]}"#,
        );
        assert_eq!(
            report.findings,
            vec![ProbeFinding {
                label: "quantum".into(),
                target: None,
                outcome: ProbeOutcome::Indeterminate,
                reason: "a later verdict".into(),
            }]
        );
        assert!(!report.is_ready(), "an unreadable verdict is not a pass");
    }

    #[test]
    fn a_garbled_document_still_reports_rather_than_panicking() {
        // The degenerate inputs the wire can hand a client: not JSON at all, the wrong shape,
        // and empty. None may panic; each degrades to the empty report, which renders as the
        // honest `0 of 0` line rather than a claim about the host.
        for garbage in ["{not json", r#"{"rows":[]}"#, "", "null"] {
            assert_eq!(
                from_document(garbage),
                ReadinessReport {
                    findings: Vec::new()
                },
                "{garbage}"
            );
        }
    }
}

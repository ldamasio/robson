//! The certificate's answers as the endpoint serializes them: one `outcome`
//! tag per kind, absent fields omitted, a refusal's error and the run it
//! names. The service's flight, stop and await are proven through the
//! router (`api/cutover_tests.rs`), its full run on PostgreSQL
//! (`cutover_tx/api_pg_tests.rs`).
use serde_json::json;

use super::*;

#[test]
fn outcomes_answer_their_documented_shapes() {
    let run = Uuid::now_v7();
    let shapes = [
        (
            Outcome::Complete { cutover_id: run, version: Some(3) },
            json!({ "outcome": "complete", "cutover_id": run, "version": 3 }),
        ),
        (
            Outcome::Complete { cutover_id: run, version: None },
            json!({ "outcome": "complete", "cutover_id": run }),
        ),
        (
            Outcome::Abandoned {
                cutover_id: run,
                abandon_reason: "operator",
            },
            json!({ "outcome": "abandoned", "cutover_id": run, "abandon_reason": "operator" }),
        ),
        (
            Outcome::Uncertain {
                cutover_id: run,
                state: "pending",
                abandon_reason: None,
            },
            json!({ "outcome": "uncertain", "cutover_id": run, "state": "pending" }),
        ),
        (
            Outcome::refused("busy", "a cutover run is in flight"),
            json!({ "outcome": "refused", "error": "busy", "detail": "a cutover run is in flight" }),
        ),
        (
            Outcome::refused("abandoned", "cutover run abandoned (month_changed)")
                .of_run(Some(run))
                .because(Some("month_changed")),
            json!({
                "outcome": "refused",
                "error": "abandoned",
                "detail": "cutover run abandoned (month_changed)",
                "cutover_id": run,
                "abandon_reason": "month_changed",
            }),
        ),
        (
            Outcome::refused("report_changed", "x").with_report(Some(json!({ "hash": "h" }))),
            json!({
                "outcome": "refused",
                "error": "report_changed",
                "detail": "x",
                "report": { "hash": "h" },
            }),
        ),
    ];
    for (outcome, expected) in shapes {
        assert_eq!(serde_json::to_value(&outcome).unwrap(), expected, "{outcome:?}");
    }
    assert_eq!(Outcome::refused("busy", "").error(), Some("busy"));
    assert_eq!(Outcome::Complete { cutover_id: run, version: None }.error(), None);
}

/// Every refusal names the run it is about; a moved run names the other
/// one; an abandoning one carries its reason; a lost `COMMIT` is never a
/// plain refusal.
#[test]
fn refusals_name_their_run_and_reason() {
    use AbandonReason as A;
    let cases = [
        (Tx2Refusal::NoPendingRun, "no_pending_run"),
        (Tx2Refusal::Abandoned(A::MonthChanged), "abandoned"),
        (Tx2Refusal::Moved(Some(7)), "version_moved"),
        (Tx2Refusal::CertificateInProgress, "certificate_in_progress"),
        (Tx2Refusal::Timeout("tx2a"), "timeout"),
        (Tx2Refusal::Uncertain("tx2b"), "uncertain"),
    ];
    for (refusal, error) in &cases {
        assert_eq!(tx2_error(refusal), *error);
    }
    let other = Uuid::now_v7();
    assert_eq!(tx2_error(&Tx2Refusal::OtherRun(other)), "other_run");
    assert_eq!(tx1_error(&Tx1Refusal::Pending(Some(other))), ("pending", Some(other)));
    assert_eq!(tx1_error(&Tx1Refusal::Uncertain(other)), ("uncertain", Some(other)));
    assert_eq!(tx1_error(&Tx1Refusal::ReportChanged), ("report_changed", None));
    assert_eq!(tx1_error(&Tx1Refusal::Timeout), ("timeout", None));
}

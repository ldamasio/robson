//! tx2's pure parts (ADR-0056 step 8m-4): the recalibration rebuilt from the
//! stored run only, an event under the run's command id reused only when it is
//! that envelope, §6.5's table, the revalidation's verdict, the reasons and
//! the statements' shape. Its transactions run on PostgreSQL in
//! `tx2_pg_tests.rs`.
use chrono::{TimeDelta, TimeZone as _};
use robson_eventlog::compute_idempotency_key;
use rust_decimal_macros::dec;
use serde_json::json;

use super::*;
use crate::cutover_report::tests::{green, symbol, CLEAN};

fn stored() -> StoredRun {
    let cutover_id = Uuid::now_v7();
    StoredRun {
        cutover_id,
        month: NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
        uid: "1234567".into(),
        report_hash: "a".repeat(64),
        v1: 4,
        previous_basis: dec!(0),
        quote_total: dec!(2100.1234567891),
        basis: dec!(0),
        command_id: run_command_id(cutover_id),
        epoch_id: Uuid::now_v7(),
        created_at: Utc.with_ymd_and_hms(2026, 12, 15, 12, 0, 0).unwrap()
            + TimeDelta::microseconds(123_456),
    }
}

/// Killer of "payload with `now()`": the event is a function of the stored
/// run, stamped with tx1's `created_at`, so a resume rebuilds the identical
/// payload, idempotency key and envelope.
#[test]
fn resumed_tx2_rebuilds_the_identical_event() {
    let run = stored();
    let tenant = Uuid::now_v7();
    let (first, again) = (rebuild(tenant, &run).unwrap(), rebuild(tenant, &run).unwrap());
    assert_eq!(first.payload, again.payload);
    assert_eq!(first.stream_key, "system:month_boundary:2026-12");
    assert_eq!(first.event_type, "capital_base_recalibrated");
    assert_eq!(
        first.payload,
        json!({
            "type": "capital_base_recalibrated",
            "previous_capital_base": "0",
            "new_capital_base": "0",
            "wallet_balance": "2100.1234567891",
            "carried_risk": "0",
            "reason": "spot_cutover_basis",
            "evidence": format!("spot_cutover:{}:{}", run.cutover_id, run.report_hash),
            "month": 12,
            "year": 2026,
            "timestamp": serde_json::to_value(run.created_at).unwrap(),
        })
    );
    let key = |rebuilt: &Rebuilt| {
        let command = rebuilt.event.command_id;
        compute_idempotency_key(tenant, &rebuilt.stream_key, command, &rebuilt.payload)
    };
    assert_eq!(key(&first), key(&again));
    for rebuilt in [&first, &again] {
        let event = &rebuilt.event;
        assert_eq!((event.tenant_id, event.command_id), (tenant, Some(run.command_id)));
        assert_eq!(
            (event.stream_key.as_str(), event.event_type.as_str()),
            (first.stream_key.as_str(), "capital_base_recalibrated")
        );
        assert_eq!(event.payload, first.payload);
        assert_eq!(event.occurred_at, run.created_at);
    }
    // Another run's recalibration is another event under another command id.
    let other = stored();
    let theirs = rebuild(tenant, &other).unwrap();
    assert_ne!(theirs.event.command_id, first.event.command_id);
    assert_ne!(key(&theirs), key(&first));
}

/// The run's command id is 8p-6's mapping of `spot_cutover:<id>` (8p PLAN-r3
/// §6.6), and a run that stores another refuses to rebuild.
#[test]
fn the_command_id_is_the_boundary_mapping_of_the_run_key() {
    let run = stored();
    let mapped = crate::boundary::command_id(&format!("spot_cutover:{}", run.cutover_id));
    assert_eq!(run_command_id(run.cutover_id), mapped);
    let foreign = StoredRun { command_id: Uuid::now_v7(), ..run };
    assert!(matches!(rebuild(Uuid::now_v7(), &foreign), Err(Tx2Refusal::UnreadableRun(_))));
}

fn existing(rebuilt: &Rebuilt) -> Existing {
    Existing {
        event_id: Uuid::now_v7(),
        event_type: rebuilt.event_type.to_string(),
        payload: rebuilt.payload.clone(),
    }
}

/// Killer of "foreign event reused": only exactly the rebuilt envelope is
/// reused; another type, any payload difference (its timestamp included,
/// which the idempotency key ignores) or a second event under the command id
/// is a different event.
#[test]
fn only_the_identical_event_under_the_command_id_is_reused() {
    let run = stored();
    let rebuilt = rebuild(Uuid::now_v7(), &run).unwrap();
    let same = existing(&rebuilt);
    assert_eq!(identity(&[], &rebuilt), Identity::None);
    assert_eq!(identity(&[same.clone()], &rebuilt), Identity::Same(same.event_id));
    let mut retyped = same.clone();
    retyped.event_type = "month_boundary_reset".into();
    let mut based = same.clone();
    based.payload["new_capital_base"] = json!("5");
    let mut restamped = same.clone();
    restamped.payload["timestamp"] = serde_json::to_value(Utc::now()).unwrap();
    let mut extended = same.clone();
    extended.payload["note"] = json!("x");
    for different in [retyped, based, restamped, extended] {
        assert_eq!(identity(&[different.clone()], &rebuilt), Identity::Different, "{different:?}");
    }
    assert_eq!(identity(&[same.clone(), existing(&rebuilt)], &rebuilt), Identity::Different);
}

/// §6.5's table: the observed version is the only arbiter, the
/// recalibration's presence says whether v₁ still needs the append.
#[test]
fn the_stage_follows_the_resume_table() {
    let run = stored();
    let rebuilt = rebuild(Uuid::now_v7(), &run).unwrap();
    let same = [existing(&rebuilt)];
    let v1 = run.v1;
    for (observed, events, expected) in [
        (Some(v1), &[][..], Ok(Stage::Append)),
        (Some(v1), &same[..], Ok(Stage::Apply)),
        (Some(v1 + 1), &same[..], Ok(Stage::Anchor)),
        (Some(v1 + 2), &same[..], Ok(Stage::Done)),
        // A bump with no recalibration is another writer's.
        (Some(v1 + 1), &[][..], Err(AbandonReason::VersionMismatch)),
        (Some(v1 + 2), &[][..], Err(AbandonReason::VersionMismatch)),
        (Some(v1 + 3), &same[..], Err(AbandonReason::VersionMismatch)),
        (Some(v1 - 1), &same[..], Err(AbandonReason::VersionMismatch)),
        (None, &[][..], Err(AbandonReason::VersionMismatch)),
    ] {
        assert_eq!(classify(v1, observed, events, &rebuilt), expected, "{observed:?}");
    }
    let mut different = existing(&rebuilt);
    different.payload["wallet_balance"] = json!("1");
    for observed in [v1, v1 + 1, v1 + 2] {
        assert_eq!(
            classify(v1, Some(observed), &[different.clone()], &rebuilt),
            Err(AbandonReason::CheckFailed)
        );
    }
    assert_eq!(Stage::Append.deltas(), (0, false, false));
    assert_eq!(Stage::Apply.deltas(), (0, true, false));
    assert_eq!(Stage::Anchor.deltas(), (1, true, true));
    assert_eq!(Stage::Done.deltas(), (2, true, true));
}

/// The revalidation's verdict: the run's month, every check, then the uid
/// and quote total tx1 stored.
#[test]
fn revalidation_abandons_on_a_month_a_check_a_uid_or_a_quote() {
    let (db, venue) = green();
    let symbol = symbol();
    let report = cutover_report::evaluate(&db, &venue, CLEAN, &symbol, Utc::now());
    assert!(report.passed());
    let decision = &report.decision;
    let run = StoredRun {
        month: decision.month,
        uid: decision.uid.clone().unwrap(),
        quote_total: decision.quote_total.unwrap(),
        ..stored()
    };
    assert_eq!(changed(&run, &report, false), None);
    let moved = StoredRun {
        month: decision.month.checked_sub_months(chrono::Months::new(1)).unwrap(),
        ..run.clone()
    };
    assert_eq!(changed(&moved, &report, false), Some(AbandonReason::MonthChanged));
    let mut failing = db.clone();
    failing.checks.insert("c8".into(), false);
    let failed = cutover_report::evaluate(&failing, &venue, CLEAN, &symbol, Utc::now());
    assert_eq!(changed(&run, &failed, false), Some(AbandonReason::CheckFailed));
    let other_uid = StoredRun { uid: "7654321".into(), ..run.clone() };
    assert_eq!(changed(&other_uid, &report, false), Some(AbandonReason::ReportChanged));
    let other_quote = StoredRun {
        quote_total: run.quote_total + dec!(0.01),
        ..run.clone()
    };
    assert_eq!(changed(&other_quote, &report, false), Some(AbandonReason::ReportChanged));
}

#[test]
fn the_abandon_reasons_are_migration_55s() {
    let reasons = [
        AbandonReason::CheckFailed,
        AbandonReason::ReportChanged,
        AbandonReason::GenerationChanged,
        AbandonReason::MonthChanged,
        AbandonReason::VersionMismatch,
        AbandonReason::Operator,
    ]
    .map(AbandonReason::as_str);
    let check = include_str!("../../../migrations/20240101000055_venue_cutovers.sql");
    for reason in reasons {
        assert!(check.contains(&format!("'{reason}'")), "{reason}");
    }
    assert_eq!(reasons, [
        "check_failed",
        "report_changed",
        "generation_changed",
        "month_changed",
        "version_mismatch",
        "operator"
    ]);
}

#[test]
fn tx2_reads_and_writes_only_what_it_names() {
    let squeeze = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let upper = |text: &str| squeeze(text).to_ascii_uppercase();
    // The reads write and lock nothing.
    for read in [PENDING_RUN, GUARD, ENVELOPE, ROWS, STAGE] {
        let text = upper(read);
        for write in [
            "INSERT ",
            "UPDATE ",
            "DELETE ",
            "FOR UPDATE",
            "FOR SHARE",
            "FOR KEY",
            "FOR NO KEY",
        ] {
            assert!(!text.contains(write), "{write}: {text}");
        }
    }
    assert_eq!(READ, "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY");
    // tx2b's one write: exactly the anchor and the activation basis, once per
    // run, behind the run's guard; the anchor without any observation.
    let write = squeeze(ANCHOR_AND_ACTIVATION);
    assert_eq!(write.matches("INSERT INTO").count(), 2, "{write}");
    let anchor =
        "INSERT INTO public.cash_anchors (anchor_id, tenant_id, venue_id, kind, cutover_id, \
                  quote)";
    assert!(write.contains(anchor), "{write}");
    assert!(write.contains("INSERT INTO public.activation_bases ("));
    assert_eq!(
        write
            .matches("ON CONFLICT (tenant_id, venue_id, cutover_id) DO NOTHING")
            .count(),
        2
    );
    let guarded = "WHERE c.cutover_id = $1 AND c.state = 'pending' AND s.capital_base = c.basis";
    assert!(write.contains(guarded), "{write}");
    assert!(!upper(ANCHOR_AND_ACTIVATION).contains("UPDATE "));
    assert!(!write.contains("as_of"), "{write}");
    // Abandonment ends only a pending run.
    let abandon = squeeze(ABANDON);
    assert!(abandon.starts_with("UPDATE public.venue_cutovers SET state = 'abandoned'"));
    assert!(abandon.ends_with("WHERE cutover_id = $1 AND state = 'pending'"));
    // The guard reads the run, the version and only the run's own stream and
    // command id.
    let guard = squeeze(GUARD);
    assert!(guard.contains("e.stream_key = $4 AND e.command_id = $5"), "{guard}");
    // The stage comparison keeps G6's durable part and the gate's counter
    // apart (§6.11.3).
    let stage = squeeze(STAGE);
    let durable = "((e.doc -> 'g6') - 'gate_counter') = ((f.doc -> 'g6') - 'gate_counter')";
    assert!(stage.contains(durable), "{stage}");
}

/// A COMMIT with no definite rejection may have landed: uncertain, as tx1's.
#[test]
fn an_unanswered_tx2_commit_is_uncertain() {
    for error in [
        sqlx::Error::Protocol("lost answer".into()),
        sqlx::Error::PoolTimedOut,
        sqlx::Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
    ] {
        assert!(matches!(commit_refusal(error, "tx2b"), Tx2Refusal::Uncertain("tx2b")));
    }
}

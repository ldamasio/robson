//! 8m-5b's completion without a database (8m PLAN-r4 §6.4, §6.7, §7.2): its
//! abandon reasons are migration 55's and 8m-5a's; its fresh read is 8m-4's
//! generation, stage, rows, events and receipt SQL and the report's C7, read
//! only, the live month last; its bounds; its verdict over each clause; and
//! the exclusive key's and the completion writes' one production caller.
use std::path::Path;

use chrono::{NaiveDate, TimeZone as _, Utc};
use rust_decimal_macros::dec;
use serde_json::json;

use super::*;
use crate::cutover_tx::{
    run_command_id,
    tx2::{receipt_name, GUARD, ROWS, STAGE},
};

fn run() -> StoredRun {
    let cutover_id = Uuid::now_v7();
    StoredRun {
        cutover_id,
        month: NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
        uid: "1234567".into(),
        report_hash: "0".repeat(64),
        v1: 4,
        previous_basis: dec!(0),
        quote_total: dec!(1805.1234567891),
        basis: dec!(0),
        command_id: run_command_id(cutover_id),
        epoch_id: Uuid::now_v7(),
        created_at: Utc.with_ymd_and_hms(2026, 12, 10, 11, 0, 0).unwrap(),
    }
}

const ANCHOR: Uuid = Uuid::from_u128(9);

/// The row of a run ready to complete: pending in its month at its scope, at
/// v₁ + 3, with its recalibration and its exact receipt, all else clean.
fn ready(run: &StoredRun, rebuilt: &Rebuilt) -> Fresh {
    let event_id = Uuid::now_v7();
    Fresh {
        state: Some("pending".into()),
        version: Some(run.v1 + 3),
        events: Json(vec![Existing {
            event_id,
            event_type: rebuilt.event_type.into(),
            payload: rebuilt.payload.clone(),
            seq: 2,
        }]),
        receipts: Json(vec![Receipt {
            projection_name: receipt_name(run.cutover_id, event_id),
            stream_key: rebuilt.stream_key.clone(),
            last_seq: 2,
        }]),
        same: true,
        written: true,
        anchor_id: Some(ANCHOR),
        no_discrepancy: true,
        unbound: true,
        scoped: true,
        c7: true,
        fresh_month: true,
    }
}

/// Killer of a dropped clause: each one, changed alone, ends the attempt
/// with its reason; a run no longer pending ends it with nothing to abandon;
/// a bump without the apply's exact receipt (another writer's, even at a zero
/// basis) is never the run's.
#[test]
fn the_verdict_refuses_each_clause_with_its_reason() {
    use AbandonReason as A;
    use Attempt::{Ended, Refused};
    let run = run();
    let rebuilt = rebuild(Uuid::now_v7(), &run).unwrap();
    let judge = |edit: fn(&mut Fresh)| {
        let mut fresh = ready(&run, &rebuilt);
        edit(&mut fresh);
        verdict(&run, &rebuilt, fresh)
    };
    assert_eq!(judge(|_| {}), Ok(ANCHOR));
    type Case = (fn(&mut Fresh), Attempt);
    let cases: [Case; 17] = [
        (|f| f.state = Some("complete".into()), Ended),
        (|f| f.state = None, Ended),
        (|f| f.fresh_month = false, Refused(A::MonthChanged)),
        (|f| f.scoped = false, Refused(A::CheckFailed)),
        (|f| f.version = f.version.map(|v| v - 1), Refused(A::VersionMismatch)),
        (|f| f.version = f.version.map(|v| v + 1), Refused(A::VersionMismatch)),
        (|f| f.version = None, Refused(A::VersionMismatch)),
        (|f| f.receipts.0.clear(), Refused(A::VersionMismatch)),
        (|f| f.receipts.0[0].last_seq = 3, Refused(A::CheckFailed)),
        (|f| f.events.0[0].payload = json!({}), Refused(A::CheckFailed)),
        (|f| f.events.0.clear(), Refused(A::CheckFailed)),
        (|f| f.same = false, Refused(A::GenerationChanged)),
        (|f| f.written = false, Refused(A::CheckFailed)),
        (|f| f.anchor_id = None, Refused(A::CheckFailed)),
        (|f| f.no_discrepancy = false, Refused(A::DiscrepancyOpen)),
        (|f| f.unbound = false, Refused(A::CheckFailed)),
        (|f| f.c7 = false, Refused(A::CheckFailed)),
    ];
    for (i, (edit, attempt)) in cases.into_iter().enumerate() {
        assert_eq!(judge(edit), Err(attempt), "case {i}");
    }
}

/// Every reason completion ends a run with is in migration 55's closed set,
/// and an observation's is 8m-5a's own.
#[test]
fn completion_abandons_with_migration_55_s_reasons() {
    use ObservationRefusal as R;
    for refusal in [
        R::Read,
        R::Partial,
        R::Uid,
        R::Quote,
        R::Total,
        R::Base,
        R::Clock,
        R::Stale,
        R::Spacing,
        R::Disagree,
    ] {
        assert_eq!(AbandonReason::from(refusal).as_str(), refusal.abandon_reason(), "{refusal:?}");
    }
    let check = include_str!("../../../../migrations/20240101000055_venue_cutovers.sql");
    for reason in [
        AbandonReason::ObservationFailed,
        AbandonReason::ObservationsDisagree,
        AbandonReason::ClockInvalid,
        AbandonReason::DiscrepancyOpen,
        AbandonReason::Timeout,
    ] {
        assert!(check.contains(&format!("'{}'", reason.as_str())), "{reason}");
    }
}

#[test]
fn refusals_map_to_their_reasons() {
    use AbandonReason as A;
    assert_eq!(gate_reason(CertificateGateRefusal::Moved), A::GenerationChanged);
    for refusal in [
        CertificateGateRefusal::Latched,
        CertificateGateRefusal::Incident,
        CertificateGateRefusal::Pending,
    ] {
        assert_eq!(gate_reason(refusal), A::CheckFailed);
    }
    assert_eq!(accounting_reason(&AccountingRefusal::VersionMoved), A::VersionMismatch);
    assert_eq!(accounting_reason(&AccountingRefusal::NoAccountingRow), A::VersionMismatch);
    assert_eq!(accounting_reason(&AccountingRefusal::StaleGeneration), A::GenerationChanged);
    assert_eq!(accounting_reason(&AccountingRefusal::Binding), A::CheckFailed);
    assert_eq!(reason_of(&sqlx::Error::PoolTimedOut), A::Timeout);
    assert_eq!(reason_of(&sqlx::Error::Protocol("lost".into())), A::CheckFailed);
}

/// Killer of duplicated or drifting read logic: the fresh read embeds 8m-4's
/// generation read verbatim and the very fragments its stage comparison,
/// rows check, guard and receipt read are built from, and the report's C7
/// clauses; it writes and locks nothing; the live UTC month is its last
/// column, on the clock.
#[test]
fn the_fresh_read_reuses_8m_4_s_and_the_report_s_sql() {
    let squeeze = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(FRESH.contains(include_str!("../../cutover_generation.sql")));
    assert!(FRESH.contains(expected_generation!("3::BIGINT", "TRUE", "TRUE")));
    assert!(STAGE.contains(expected_generation!("$3::BIGINT", "$4::BOOLEAN", "$5::BOOLEAN")));
    assert!(FRESH.contains(same_generation!("(SELECT epoch_id = $6 FROM c)")));
    assert!(STAGE.contains(same_generation!("$6::BOOLEAN")));
    assert!(FRESH.contains(tx2_rows!()) && ROWS.contains(tx2_rows!()));
    assert!(FRESH.contains(command_events!("$1", "$5", "(SELECT command_id FROM c)")));
    assert!(GUARD.contains(command_events!("$2", "$4", "$5")));
    assert!(FRESH.contains(run_receipts!("$4", "$1")) && GUARD.contains(run_receipts!("$1", "$2")));
    let report = include_str!("../../cutover_report.sql");
    assert!(report.contains(c7_epochs!()));
    for clause in [
        "(SELECT count(*) FROM public.recovery_incidents WHERE tenant_id = $1 AND released_at IS NULL)",
        "(SELECT count(*) FROM public.stream_suspensions WHERE tenant_id = $1)",
        "(SELECT count(*) FROM public.order_intents_blocking_rollback)",
        "COALESCE((SELECT clean FROM epochs WHERE n = 2), FALSE)",
    ] {
        assert!(report.contains(clause) && FRESH.contains(clause), "{clause}");
    }
    // The report's epoch is its $3; completion's is $6.
    assert!(report.contains("COALESCE((SELECT epoch_id = $3 FROM epochs WHERE n = 1), FALSE)"));
    assert!(FRESH.contains("COALESCE((SELECT epoch_id = $6 FROM epochs WHERE n = 1), FALSE)"));
    let fresh = squeeze(FRESH);
    let last = squeeze(concat!(fresh_month!(), " FROM c), FALSE) AS fresh_month"));
    assert!(fresh.ends_with(&last), "{fresh}");
    let upper = fresh.to_ascii_uppercase();
    for write in [
        "INSERT ",
        "UPDATE ",
        "DELETE ",
        "FOR UPDATE",
        "FOR SHARE",
        "FOR KEY",
        "FOR NO KEY",
    ] {
        assert!(!upper.contains(write), "{write}");
    }
    let status = squeeze(STATUS).to_ascii_uppercase();
    assert!(!status.contains("UPDATE ") && !status.contains("FOR "));
}

/// §6.4 step 1 and §6.11.4: READ COMMITTED, the balance pool's 2 s / 5 s /
/// 5 s, a 30 s client deadline.
#[test]
fn completion_runs_read_committed_within_its_bounds() {
    let source = include_str!("completion.rs");
    assert!(source.contains(r#".begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")"#));
    assert_eq!(
        BOUNDS,
        "SELECT set_config('lock_timeout', '2s', true), set_config('statement_timeout', '5s', \
         true), set_config('idle_in_transaction_session_timeout', '5s', true)"
    );
    assert_eq!(COMPLETION_BOUND, Duration::from_secs(30));
}

/// Production `.rs` files under `root` (any path naming a test excluded)
/// whose text holds `needle`, relative to `root`.
fn naming(root: &Path, needle: &str) -> Vec<String> {
    let mut pending = vec![root.to_path_buf()];
    let mut found = Vec::new();
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(root).unwrap().display().to_string();
            if path.is_dir() {
                pending.push(path);
            } else if relative.ends_with(".rs") && !relative.contains("test") {
                let text = std::fs::read_to_string(&path).unwrap();
                if text.contains(needle) {
                    found.push(relative);
                }
            }
        }
    }
    found.sort();
    found
}

/// Killer of "the exclusive key or its lent proof reaches another writer":
/// in production, only this module takes the key exclusive and calls the
/// completion writes; only the certificate module names the exclusive SQL.
#[test]
fn the_exclusive_key_has_one_production_holder() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let robsond = manifest.join("src");
    assert_eq!(naming(&robsond, "exclude("), ["cutover_tx/tx2/completion.rs"]);
    assert_eq!(naming(&robsond, "write_completion("), [
        "cutover_completion_writes.rs",
        "cutover_tx/tx2/completion.rs"
    ]);
    assert_eq!(naming(&robsond, "pg_advisory_xact_lock("), Vec::<String>::new());
    assert_eq!(naming(&robsond, "certificate::EXCLUSIVE"), Vec::<String>::new());
    let eventlog = manifest.join("../robson-eventlog/src");
    assert_eq!(naming(&eventlog, "pg_advisory_xact_lock("), ["certificate.rs"]);
}

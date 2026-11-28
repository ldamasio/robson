//! tx1's pure parts (ADR-0056 step 8m-4): which run of the venue lets a new
//! one start, the approval check over the report's own evaluation, the insert
//! and COMMIT refusals, and the statements' shape. Its transaction runs on
//! PostgreSQL in `cutover_tx_pg_tests.rs`.
use robson_exec::venue::VenueId;
use serde_json::json;

use super::*;
use crate::{
    balance_accounting::GenerationCell,
    cutover_report::tests::{green, symbol, CLEAN},
};

fn accounting() -> BalanceAccounting {
    BalanceAccounting::for_daemon(
        robson_exec::venue::AccountKind::BalanceAccount,
        Uuid::now_v7(),
        &VenueId::new(VenueId::BINANCE_SPOT),
        &GenerationCell::default(),
    )
    .expect("a balance account builds a context")
}

#[test]
fn only_no_run_or_an_abandoned_one_lets_tx1_start() {
    let id = Uuid::now_v7();
    let run = |state: &str| json!({"cutover_id": id, "state": state, "abandon_reason": null});
    assert!(no_open_run(None).is_ok());
    assert!(no_open_run(Some(&run("abandoned"))).is_ok());
    assert!(
        matches!(no_open_run(Some(&run("pending"))), Err(Tx1Refusal::Pending(Some(p))) if p == id)
    );
    assert!(matches!(
        no_open_run(Some(&run("complete"))),
        Err(Tx1Refusal::Certified(Some(c))) if c == id
    ));
    // Fail closed: an unknown state or no state is no permission.
    for unreadable in [run("done"), json!({"cutover_id": id}), json!([])] {
        assert!(
            matches!(no_open_run(Some(&unreadable)), Err(Tx1Refusal::UnreadableRun(_))),
            "{unreadable}"
        );
    }
}

fn input<'a>(
    accounting: &'a BalanceAccounting,
    symbol: &'a Symbol,
    venue: &'a VenueFacts,
    approved_hash: &'a str,
) -> Tx1Input<'a> {
    Tx1Input {
        accounting,
        epoch: Uuid::now_v7(),
        symbol,
        venue,
        runtime: CLEAN,
        approved_hash,
        gate_generation: 0,
    }
}

#[test]
fn the_report_must_pass_at_the_approved_hash() {
    let accounting = accounting();
    let (db, venue) = green();
    let symbol = symbol();
    let hash = cutover_report::evaluate(&db, &venue, CLEAN, &symbol, Utc::now()).hash;
    // The same evidence passes at its hash, whatever the evaluation's time.
    let report = approved(&db, input(&accounting, &symbol, &venue, &hash)).expect("approved");
    assert_eq!(report.hash, hash);
    // Another hash is a changed report, even when every check passes.
    let other = "0".repeat(64);
    assert!(matches!(
        approved(&db, input(&accounting, &symbol, &venue, &other)),
        Err(Tx1Refusal::ReportChanged)
    ));
    // Changed venue evidence changes the hash.
    let mut richer = venue.clone();
    richer.account.as_mut().expect("green account").holdings[0].1.free +=
        rust_decimal::Decimal::ONE;
    assert!(matches!(
        approved(&db, input(&accounting, &symbol, &richer, &hash)),
        Err(Tx1Refusal::ReportChanged)
    ));
    // A failing check refuses by its id.
    let mut failing = db.clone();
    failing.checks.insert("c8".into(), false);
    assert!(matches!(
        approved(&failing, input(&accounting, &symbol, &venue, &hash)),
        Err(Tx1Refusal::CheckFailed(ids)) if ids == ["c8"]
    ));
    // A pending run refuses before any evaluation.
    let mut pending = db.clone();
    pending.run = Some(json!({"cutover_id": Uuid::now_v7(), "state": "pending"}));
    assert!(matches!(
        approved(&pending, input(&accounting, &symbol, &venue, &hash)),
        Err(Tx1Refusal::Pending(Some(_)))
    ));
}

#[test]
fn a_refused_insert_or_commit_is_classified_fail_closed() {
    // Not a database answer: the insert failed, nothing landed.
    assert!(matches!(insert_refusal(sqlx::Error::PoolTimedOut), Tx1Refusal::Database(_)));
    // A COMMIT with no definite rejection may have landed the run.
    let id = Uuid::now_v7();
    for error in [
        sqlx::Error::Protocol("lost answer".into()),
        sqlx::Error::PoolTimedOut,
        sqlx::Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
    ] {
        assert!(matches!(commit_refusal(error, id), Tx1Refusal::Uncertain(u) if u == id));
    }
}

#[test]
fn tx1_reads_and_writes_only_what_it_names() {
    let squeeze = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    // A read-write snapshot, never weakened to READ COMMITTED.
    assert_eq!(BEGIN, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    // The run is born pending; its generation is the server's own text.
    let insert = squeeze(INSERT_PENDING);
    assert!(insert.starts_with("INSERT INTO public.venue_cutovers ("), "{insert}");
    assert!(
        insert.contains("'pending'") && insert.contains("$9::JSONB") && insert.ends_with("now())")
    );
    assert!(!insert.contains("ON CONFLICT"), "the one-pending index must refuse: {insert}");
    // The generation statement reads only, locks nothing and is the report's
    // month.
    let code: String = GENERATION
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_uppercase();
    for write in [
        "INSERT INTO",
        "UPDATE PUBLIC.",
        "DELETE FROM",
        "FOR SHARE",
        "FOR KEY",
        "FOR NO KEY",
    ] {
        assert!(!code.contains(write), "{write}");
    }
    assert!(GENERATION.contains("date_trunc('month', now() AT TIME ZONE 'UTC')"));
    assert!(GENERATION.contains("'schema_version', 1,"));
    assert!(GENERATION.contains("encode(sha256(convert_to(g.doc::TEXT, 'UTF8')), 'hex')"));
}

//! C-3 publication proofs (C3-DESIGN-r5 §2). Pure: the precedence table,
//! the tail's binding, both guards' qualifications, the reconciliation and
//! the engine-capital fence. PostgreSQL 16 (`publication_pg_tests.rs`): the
//! recalibration lands once per revision; crashes, lost answers and
//! inconclusive confirmations; stale applies across processes; foreign
//! state; durable suspensions on every boundary write; measured counts.
use chrono::{TimeDelta, TimeZone as _};
use rust_decimal_macros::dec;

use super::*;

const SPOT: &str = "binance:spot";
const RESET: Uuid = Uuid::from_u128(0xe0);
const RECAL_2: Uuid = Uuid::from_u128(0xe2);
const RECAL_3: Uuid = Uuid::from_u128(0xe3);
const HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn scope() -> Scope<'static> {
    Scope { venue: SPOT, year: 2027, number: 1 }
}

fn january() -> NaiveDate {
    NaiveDate::from_ymd_opt(2027, 1, 1).unwrap()
}

fn b() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).single().unwrap()
}

fn t_r() -> DateTime<Utc> {
    b() + TimeDelta::minutes(5)
}

fn reset_event() -> Tail {
    Tail {
        event_id: RESET,
        command_id: None,
        body: Body::Reset,
    }
}

/// Revision `n`'s recalibration from `previous` to `new`.
fn recal(id: Uuid, n: i32, previous: Decimal, new: Decimal, risk: Decimal) -> Tail {
    Tail {
        event_id: id,
        command_id: Some(scope().recal(n)),
        body: Body::Recal {
            previous,
            new,
            risk,
            year: 2027,
            month: 1,
            evidence: scope().evidence(n, HASH),
        },
    }
}

/// January complete at revision 1, basis 1805, nothing recorded or landed.
fn owed() -> View {
    View {
        state: "complete".into(),
        revision: 1,
        effective_basis: Some(dec!(1805)),
        reset_revision: None,
        reset_basis: None,
        published_revision: None,
        published_basis: None,
        reset_risk: None,
        month: (None, None, None),
        events: 0,
        bound: vec![],
        tail: vec![],
        receipted: false,
    }
}

/// [`owed`] with its reset recorded and stored, not applied.
fn recorded() -> View {
    View {
        reset_revision: Some(1),
        reset_basis: Some(dec!(1805)),
        published_revision: Some(1),
        published_basis: Some(dec!(1805)),
        reset_risk: Some(dec!(0)),
        events: 1,
        bound: vec![(RESET, t_r())],
        tail: vec![reset_event()],
        ..owed()
    }
}

/// [`recorded`] carried by `monthly_state`.
fn carried() -> View {
    View {
        month: (Some(t_r()), Some(dec!(1805.00000000)), Some(dec!(0))),
        ..recorded()
    }
}

/// Revision 2 (basis 1900, risk 12.5) published after the carried reset,
/// not applied.
fn recal_published() -> View {
    View {
        revision: 2,
        effective_basis: Some(dec!(1900)),
        published_revision: Some(2),
        published_basis: Some(dec!(1900)),
        tail: vec![
            recal(RECAL_2, 2, dec!(1805), dec!(1900), dec!(12.5)),
            reset_event(),
        ],
        ..carried()
    }
}

/// [`recal_published`] applied, with its receipt.
fn recal_applied() -> View {
    View {
        month: (Some(t_r()), Some(dec!(1900)), Some(dec!(12.5))),
        receipted: true,
        ..recal_published()
    }
}

fn step(view: &View) -> Result<Step, Refusal> {
    classify_publication(Some(view), &scope())
}

#[test]
fn recal_command_id_is_deterministic() {
    let two = recal_command_id(SPOT, 2027, 1, 2);
    assert_eq!(two, recal_command_id(SPOT, 2027, 1, 2));
    assert_eq!(two, command_id_of("boundary_recal:binance_spot:2027-01:2"));
    assert_ne!(two, recal_command_id(SPOT, 2027, 1, 3));
    assert_ne!(two, recal_command_id(SPOT, 2027, 2, 2));
    assert_ne!(two, reset_command_id(SPOT, 2027, 1));
    assert_eq!(
        scope().receipt(RESET),
        format!("boundary_publication:binance_spot:2027-01:{RESET}")
    );
}

fn command_id_of(name: &str) -> Uuid {
    super::super::command_id(name)
}

#[test]
fn classify_publication_precedence_table() {
    // 1
    assert_eq!(classify_publication(None, &scope()).unwrap(), Step::NotDue);
    for state in ["pending", "reopened"] {
        let row = View { state: state.into(), ..owed() };
        assert_eq!(step(&row).unwrap(), Step::NotDue, "{state}");
    }
    // 2
    let landed = View {
        month: (Some(b()), Some(dec!(1)), Some(dec!(0))),
        ..owed()
    };
    assert!(matches!(step(&landed), Err(Refusal::Foreign)));
    // 3
    assert_eq!(step(&owed()).unwrap(), Step::AppendReset { revision: 1 });
    // 4
    for unbound in [
        View { events: 2, ..recorded() },
        View { bound: vec![], ..recorded() },
        View { tail: vec![], ..recorded() },
        View {
            tail: vec![recal(RECAL_2, 2, dec!(1805), dec!(1900), dec!(0))],
            ..recorded()
        },
        View {
            published_basis: Some(dec!(1)),
            ..recorded()
        },
    ] {
        assert!(matches!(step(&unbound), Err(Refusal::Unbound(_))), "{unbound:?}");
    }
    // 5
    assert_eq!(step(&recorded()).unwrap(), Step::HealReset { event_id: RESET });
    let newer = View {
        month: (None, None, None),
        ..recal_published()
    };
    assert!(matches!(step(&newer), Err(Refusal::NewerPointer(1))));
    // 6
    let other_time = View {
        month: (Some(b()), Some(dec!(1805)), Some(dec!(0))),
        ..carried()
    };
    assert!(matches!(step(&other_time), Err(Refusal::Foreign)));
    // 7 then 10, and 7 then 9
    assert!(matches!(step(&carried()).unwrap(), Step::Reflected { .. }));
    let revised = View {
        revision: 2,
        effective_basis: Some(dec!(1900)),
        ..carried()
    };
    assert!(matches!(
        step(&revised).unwrap(),
        Step::AppendRecal { revision: 2, basis, .. } if basis == dec!(1900)
    ));
    let negative = View {
        revision: 2,
        effective_basis: Some(dec!(-5)),
        ..carried()
    };
    assert!(matches!(
        step(&negative).unwrap(),
        Step::AppendRecal { basis, .. } if basis == Decimal::ZERO
    ));
    assert!(matches!(step(&recal_applied()).unwrap(), Step::Reflected { .. }));
    // 8
    let Step::HealRecal { chain } = step(&recal_published()).unwrap() else {
        panic!("the pointer's one unapplied recalibration heals");
    };
    assert_eq!((chain.pointer, chain.pointer_id), (2, RECAL_2));
    assert_eq!(chain.predecessor.unwrap().base, dec!(1805));
    assert_eq!(chain.current.base, dec!(1900));
    // 8′
    for foreign in [
        // A receipt of p with M ≠ C.
        View {
            month: (Some(t_r()), Some(dec!(1805)), Some(dec!(0))),
            ..recal_applied()
        },
        // M = C without a receipt.
        View { receipted: false, ..recal_applied() },
        // M neither C nor P.
        View {
            month: (Some(t_r()), Some(dec!(7)), Some(dec!(0))),
            ..recal_published()
        },
        // At the reset, another base or risk.
        View {
            month: (Some(t_r()), Some(dec!(12000)), Some(dec!(0))),
            ..carried()
        },
        View {
            month: (Some(t_r()), Some(dec!(1805)), Some(dec!(1))),
            ..carried()
        },
    ] {
        assert!(matches!(step(&foreign), Err(Refusal::Foreign)), "{foreign:?}");
    }
}

/// Rules 7 and 8 in both orders: carried wins only with the receipt; the
/// predecessor heals only without one.
#[test]
fn rules_seven_and_eight_never_overlap() {
    // M = P = C cannot be: a recalibration is appended only on a changed
    // base. M = C with the receipt is carried; M = P with it is foreign.
    let restored = View {
        month: (Some(t_r()), Some(dec!(1805)), Some(dec!(0))),
        ..recal_applied()
    };
    assert!(matches!(step(&restored), Err(Refusal::Foreign)));
    assert!(matches!(step(&recal_applied()), Ok(Step::Reflected { .. })));
    assert!(matches!(step(&recal_published()), Ok(Step::HealRecal { .. })));
}

/// r3's counterexample: after recalibration p applied, a foreign writer
/// restores P. The receipt says p was applied, so P is foreign, never healed.
#[test]
fn a_foreign_restore_of_the_predecessor_after_an_applied_recalibration_is_refused() {
    let restored = View {
        month: (Some(t_r()), Some(dec!(1805)), Some(dec!(0))),
        ..recal_applied()
    };
    assert!(matches!(step(&restored), Err(Refusal::Foreign)));
}

#[test]
fn the_last_two_events_bind_the_pointer_and_its_predecessor() {
    // A gap in revisions: the reset at 1, the pointer at 3, its predecessor
    // the reset.
    let gap = View {
        revision: 3,
        published_revision: Some(3),
        published_basis: Some(dec!(1900)),
        tail: vec![
            recal(RECAL_3, 3, dec!(1805), dec!(1900), dec!(0)),
            reset_event(),
        ],
        ..carried()
    };
    assert!(matches!(step(&gap), Ok(Step::HealRecal { chain }) if chain.pointer == 3));
    // Two recalibrations: 3 after 2.
    let chained = View {
        revision: 3,
        published_revision: Some(3),
        published_basis: Some(dec!(2000)),
        month: (Some(t_r()), Some(dec!(1900)), Some(dec!(12.5))),
        receipted: false,
        tail: vec![
            recal(RECAL_3, 3, dec!(1900), dec!(2000), dec!(1)),
            recal(RECAL_2, 2, dec!(1805), dec!(1900), dec!(12.5)),
        ],
        ..carried()
    };
    let Ok(Step::HealRecal { chain }) = step(&chained) else {
        panic!("{:?}", step(&chained));
    };
    assert_eq!(chain.predecessor.unwrap().risk, dec!(12.5));
    // An unexpected event type as the latest or as the predecessor.
    let other = Tail {
        event_id: RECAL_3,
        command_id: None,
        body: Body::Other,
    };
    for tail in [vec![other.clone(), reset_event()], vec![
        recal(RECAL_3, 3, dec!(1805), dec!(1900), dec!(0)),
        other.clone(),
    ]] {
        let row = View { tail, ..gap.clone() };
        assert!(matches!(step(&row), Err(Refusal::Unbound(_))), "{row:?}");
    }
    // A predecessor whose command id does not match its parsed q.
    let mut wrong = recal(RECAL_2, 2, dec!(1805), dec!(1900), dec!(12.5));
    wrong.command_id = Some(scope().recal(4));
    let row = View {
        tail: vec![chained.tail[0].clone(), wrong],
        ..chained.clone()
    };
    assert!(matches!(step(&row), Err(Refusal::Unbound(_))));
    // A predecessor at or after the pointer.
    let later = recal(RECAL_2, 3, dec!(1805), dec!(1900), dec!(12.5));
    let row = View {
        tail: vec![chained.tail[0].clone(), later],
        ..chained.clone()
    };
    assert!(matches!(step(&row), Err(Refusal::Unbound(_))));
    // A broken chain: p's previous base is not P's.
    let broken = View {
        tail: vec![
            recal(RECAL_2, 2, dec!(1700), dec!(1900), dec!(12.5)),
            reset_event(),
        ],
        ..recal_published()
    };
    assert!(matches!(step(&broken), Err(Refusal::Unbound(_))));
    // The pointer's event under another revision's command id, or carrying
    // another basis.
    let mut moved = recal(RECAL_2, 2, dec!(1805), dec!(1900), dec!(12.5));
    moved.command_id = Some(scope().recal(3));
    let row = View {
        tail: vec![moved, reset_event()],
        ..recal_published()
    };
    assert!(matches!(step(&row), Err(Refusal::Unbound(_))));
    let row = View {
        published_basis: Some(dec!(1901)),
        ..recal_published()
    };
    assert!(matches!(step(&row), Err(Refusal::Unbound(_))));
    // Another month's evidence.
    let mut other_month = recal(RECAL_2, 2, dec!(1805), dec!(1900), dec!(12.5));
    if let Body::Recal { month, .. } = &mut other_month.body {
        *month = 2;
    }
    let row = View {
        tail: vec![other_month, reset_event()],
        ..recal_published()
    };
    assert!(matches!(step(&row), Err(Refusal::Unbound(_))));
}

#[test]
fn evidence_names_only_this_months_revision() {
    let s = scope();
    assert_eq!(s.evidence_revision(&s.evidence(7, HASH)), Some(7));
    for bad in [
        format!("boundary_revision:binance_spot:2027-02:7:{HASH}"),
        format!("boundary_revision:binance_spot:2027-01:0:{HASH}"),
        format!("boundary_revision:binance_spot:2027-01:x:{HASH}"),
        "boundary_revision:binance_spot:2027-01:7:abc".to_string(),
        format!("manual:binance_spot:2027-01:7:{HASH}"),
    ] {
        assert_eq!(s.evidence_revision(&bad), None, "{bad}");
    }
}

fn chain_at_reset() -> Chain {
    let Ok(Step::Reflected { chain }) = step(&carried()) else {
        unreachable!()
    };
    chain
}

fn recal_guard() -> RecalGuardRow {
    RecalGuardRow {
        state: "complete".into(),
        revision: 2,
        effective_basis: Some(dec!(1900)),
        reset_revision: Some(1),
        published_revision: Some(1),
        published_basis: Some(dec!(1805)),
        anchor: Some((Uuid::from_u128(0xa0), b())),
        quote_b: Some(dec!(1900)),
        downside_total: Some(dec!(12.5)),
        stored: Some((1, 0, 1)),
        evidence_hash: Some(HASH.into()),
        observed: (1, 0, 1),
        month: (Some(t_r()), Some(dec!(1805)), Some(dec!(0))),
        receipted: true,
        unsuspended: true,
    }
}

fn recal_input() -> Recal<'static> {
    Recal {
        month: january(),
        revision: 2,
        stream: "system:month_boundary:2027-01",
        now: t_r(),
        assets: &[],
        chain: chain_at_reset(),
        pointer_receipt: None,
    }
}

#[test]
fn the_recalibration_guard_qualifies_only_the_views_chain() {
    let approved = qualify_recal(&[recal_guard()], &recal_input()).unwrap();
    assert_eq!((approved.reset.basis, approved.reset.risk), (dec!(1900), dec!(12.5)));
    assert!(matches!(qualify_recal(&[], &recal_input()), Err(Refusal::NoSnapshot)));
    let cases: [(RecalGuardRow, fn(&Refusal) -> bool); 10] = [
        (RecalGuardRow { unsuspended: false, ..recal_guard() }, |r| {
            matches!(r, Refusal::Suspended(_))
        }),
        (
            RecalGuardRow {
                state: "reopened".into(),
                ..recal_guard()
            },
            |r| matches!(r, Refusal::Stale { .. }),
        ),
        (RecalGuardRow { revision: 3, ..recal_guard() }, |r| {
            matches!(r, Refusal::Stale { .. })
        }),
        (
            RecalGuardRow {
                published_revision: Some(2),
                ..recal_guard()
            },
            |r| matches!(r, Refusal::Stale { .. }),
        ),
        (
            RecalGuardRow {
                published_basis: Some(dec!(1)),
                ..recal_guard()
            },
            |r| matches!(r, Refusal::Stale { .. }),
        ),
        // A foreign writer between the view and the append.
        (
            RecalGuardRow {
                month: (Some(t_r()), Some(dec!(12000)), Some(dec!(0))),
                ..recal_guard()
            },
            |r| matches!(r, Refusal::Foreign),
        ),
        (RecalGuardRow { receipted: false, ..recal_guard() }, |r| {
            matches!(r, Refusal::Foreign)
        }),
        (RecalGuardRow { quote_b: None, ..recal_guard() }, |r| {
            matches!(r, Refusal::NoRevision(2))
        }),
        (RecalGuardRow { observed: (2, 0, 1), ..recal_guard() }, |r| {
            matches!(r, Refusal::InputsChanged { .. })
        }),
        (
            RecalGuardRow {
                effective_basis: Some(dec!(0.000000001)),
                ..recal_guard()
            },
            |r| matches!(r, Refusal::Inexact(2)),
        ),
    ];
    for (row, expected) in cases {
        let refused = qualify_recal(&[row.clone()], &recal_input()).unwrap_err();
        assert!(expected(&refused), "{row:?}: {refused}");
    }
}

fn target() -> Target<'static> {
    Target {
        month: january(),
        stream: "system:month_boundary:2027-01",
        event_id: RECAL_2,
        revision: 2,
        predecessor: Tuple {
            reset_at: t_r(),
            base: dec!(1805),
            risk: dec!(0),
        },
        current: Tuple {
            reset_at: t_r(),
            base: dec!(1900),
            risk: dec!(12.5),
        },
    }
}

fn apply_guard() -> ApplyGuardRow {
    ApplyGuardRow {
        published_revision: Some(2),
        published_basis: Some(dec!(1900)),
        reset_revision: Some(1),
        month: (Some(t_r()), Some(dec!(1805)), Some(dec!(0))),
        receipted: false,
        unsuspended: true,
    }
}

#[test]
fn the_apply_guard_pins_the_pointer_the_reset_and_the_predecessor() {
    let t = target();
    assert_eq!(qualify_apply(Some(&apply_guard()), &t).unwrap(), Verdict::Apply);
    let applied = ApplyGuardRow {
        receipted: true,
        month: (Some(t_r()), Some(dec!(1900)), Some(dec!(12.5))),
        ..apply_guard()
    };
    assert_eq!(qualify_apply(Some(&applied), &t).unwrap(), Verdict::Applied);
    assert!(matches!(qualify_apply(None, &t), Err(Refusal::NoSnapshot)));
    let cases: [(ApplyGuardRow, fn(&Refusal) -> bool); 7] = [
        (ApplyGuardRow { unsuspended: false, ..apply_guard() }, |r| {
            matches!(r, Refusal::Suspended(_))
        }),
        // A newer publication: the stale apply writes nothing.
        (
            ApplyGuardRow {
                published_revision: Some(3),
                ..apply_guard()
            },
            |r| matches!(r, Refusal::Superseded(Some(3), 2)),
        ),
        (
            ApplyGuardRow {
                published_basis: Some(dec!(2000)),
                ..apply_guard()
            },
            |r| matches!(r, Refusal::Superseded(..)),
        ),
        (ApplyGuardRow { reset_revision: None, ..apply_guard() }, |r| {
            matches!(r, Refusal::Superseded(..))
        }),
        // Another reset time: never the authored reset.
        (
            ApplyGuardRow {
                month: (Some(b()), Some(dec!(1805)), Some(dec!(0))),
                ..apply_guard()
            },
            |r| matches!(r, Refusal::Foreign),
        ),
        (
            ApplyGuardRow {
                month: (Some(t_r()), Some(dec!(1805)), Some(dec!(1))),
                ..apply_guard()
            },
            |r| matches!(r, Refusal::Foreign),
        ),
        // A receipt with C not carried.
        (ApplyGuardRow { receipted: true, ..apply_guard() }, |r| {
            matches!(r, Refusal::Foreign)
        }),
    ];
    for (row, expected) in cases {
        let refused = qualify_apply(Some(&row), &t).unwrap_err();
        assert!(expected(&refused), "{row:?}: {refused}");
    }
}

fn applied_publication(outcome: Outcome) -> Publication {
    Publication { outcome, basis: Some(dec!(1805)) }
}

#[tokio::test]
async fn reset_applied_by_heal_clears_the_previous_months_halt() {
    let breaker = CircuitBreaker::default();
    breaker.latch_for_test(Some(b() - TimeDelta::hours(1))).await;
    let reconciliation = Reconciliation::default();
    let event = reconciliation
        .reconcile(&breaker, january(), t_r(), &applied_publication(Outcome::ResetHealed))
        .await;
    assert!(matches!(
        event,
        Some(DaemonEvent::MonthBoundaryProcessed { year: 2027, month: 1, capital_base })
            if capital_base == dec!(1805)
    ));
    assert!(!breaker.blocks_new_entries().await);
}

#[tokio::test]
async fn replays_never_clear_a_halt_of_the_new_month() {
    for latched in [b(), b() + TimeDelta::minutes(1)] {
        let breaker = CircuitBreaker::default();
        breaker.latch_for_test(Some(latched)).await;
        let reconciliation = Reconciliation::default();
        for outcome in [
            Outcome::Reflected,
            Outcome::RecalHealed(2),
            Outcome::ResetAppended,
        ] {
            let _ = reconciliation
                .reconcile(&breaker, january(), t_r(), &applied_publication(outcome))
                .await;
            assert!(breaker.blocks_new_entries().await, "{latched} {outcome:?}");
        }
    }
}

#[tokio::test]
async fn a_halt_without_a_trigger_time_is_kept() {
    let breaker = CircuitBreaker::default();
    breaker.latch_for_test(None).await;
    let event = Reconciliation::default()
        .reconcile(&breaker, january(), t_r(), &applied_publication(Outcome::ResetAppended))
        .await;
    assert!(event.is_some(), "the broadcast still goes out");
    assert!(breaker.blocks_new_entries().await);
}

#[tokio::test]
async fn reconciliation_is_current_month_and_once_per_process() {
    let breaker = CircuitBreaker::default();
    let reconciliation = Reconciliation::default();
    let reset = applied_publication(Outcome::ResetAppended);
    // Not yet applied: nothing, and the month is not spent.
    let not_due = Publication { outcome: Outcome::NotDue, basis: None };
    assert!(reconciliation.reconcile(&breaker, january(), t_r(), &not_due).await.is_none());
    // A past month: nothing.
    let in_february = Utc.with_ymd_and_hms(2027, 2, 1, 0, 1, 0).single().unwrap();
    assert!(reconciliation
        .reconcile(&breaker, january(), in_february, &reset)
        .await
        .is_none());
    // Once.
    assert!(reconciliation.reconcile(&breaker, january(), t_r(), &reset).await.is_some());
    breaker.latch_for_test(Some(b() - TimeDelta::hours(1))).await;
    for outcome in [Outcome::Reflected, Outcome::RecalAppended(2)] {
        let again = applied_publication(outcome);
        assert!(reconciliation.reconcile(&breaker, january(), t_r(), &again).await.is_none());
    }
    assert!(breaker.blocks_new_entries().await, "a second call clears nothing");
    // A restart loses the memory: once more, clearing only a halt before B.
    let restarted = Reconciliation::default();
    assert!(restarted.reconcile(&breaker, january(), t_r(), &reset).await.is_some());
    assert!(!breaker.blocks_new_entries().await);
}

/// C-3 §1.5's fence: nothing under `boundary/` writes the engine's capital
/// directly; it moves only through the owner's snapshot sync. C-3a adds the
/// ordinary tick's composition.
#[test]
fn boundary_never_writes_engine_capital_directly() {
    let sources = [
        include_str!("../boundary.rs"),
        include_str!("publication.rs"),
        include_str!("first_reset.rs"),
        include_str!("completion.rs"),
        include_str!("completion_writes.rs"),
        include_str!("context.rs"),
        include_str!("mark.rs"),
        include_str!("validity.rs"),
        // C-3a: the ordinary tick's completion composition.
        include_str!("tick.rs"),
    ];
    for source in sources {
        for forbidden in [
            "update_engine_capital",
            "apply_capital_stamp",
            "with_capital(",
        ] {
            assert!(!source.contains(forbidden), "{forbidden}");
        }
    }
    let sync = &include_str!("publication.rs")[include_str!("publication.rs")
        .find("pub(crate) async fn sync_engine_capital")
        .unwrap()..];
    let body = &sync[..sync.find("\n}\n").unwrap()];
    assert!(body.contains("manager.observe_balance_capital().await"), "{body}");
    assert_eq!(body.matches(".await").count(), 1, "{body}");
}

#[path = "publication_pg_tests.rs"]
mod pg;

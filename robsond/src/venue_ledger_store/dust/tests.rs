//! 8l-6c's decision on facts already read: each refusal in its order, each on
//! facts that are otherwise a valid close, and the replay rule.
use chrono::TimeZone as _;
use rust_decimal_macros::dec;

use super::*;

fn at(day: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, day, 12, 0, 0).unwrap()
}

/// v16's worked example (a) at its close: D 0.00000989, R 0.00007, covered.
fn covered() -> Facts {
    Facts {
        venue_known: true,
        found: true,
        partitioned: true,
        positive: true,
        cohort: true,
        entry_orders: 1,
        entry_filled: true,
        net_bounded: true,
        fee_final: true,
        last_fill_at: Some(at(5)),
        entry_dust: Some(dec!(0.00000989)),
        write_off: Some(dec!(0.00007)),
        pooled: Some(dec!(0.00007989)),
        min_unchanged: Some(true),
        min_notional: Some(dec!(5)),
        price: Some("65889.6444".into()),
        price_fits: Some(true),
        unsellable: Some(true),
        within_charge: Some(true),
        guard: Some([dec!(0.0001), dec!(0.00003), dec!(0.00000011)]),
        ..Facts::default()
    }
}

fn request(envelope: Option<Envelope>) -> DustClose<'static> {
    DustClose {
        position_id: Uuid::nil(),
        assets: CommissionAssets {
            symbol: "BTCUSDT",
            base: "BTC",
            quote: "USDT",
        },
        close_at: at(6),
        clock: ClockEvidence {
            sample_id: Uuid::nil(),
            wall_delta_ms: 0,
            mono_delta_ms: 0,
            verdict: ClockVerdict::Valid,
        },
        envelope,
    }
}

fn envelope() -> Option<Envelope> {
    Some(Envelope { mark: dec!(60000), min_notional: dec!(5) })
}

fn refusal(facts: &Facts, request: &DustClose<'_>) -> String {
    match decide(facts, request) {
        Ok(decision) => format!("decided {decision:?}"),
        Err(refusal) => format!("{refusal:?}"),
    }
}

#[test]
fn a_covered_write_off_is_written_with_its_evidence() {
    let decided = decide(&covered(), &request(envelope())).unwrap();
    assert_eq!(
        decided,
        Decision::Write(DustRow {
            entry_dust: dec!(0.00000989),
            write_off: dec!(0.00007),
            pooled: dec!(0.00007989),
            close_at: at(6),
            last_fill_at: at(5),
            covered: Some(Covered {
                min_notional: dec!(5),
                write_off_price: dec!(65889.6444)
            }),
        })
    );
}

#[test]
fn a_sold_out_close_needs_no_envelope_and_stores_no_evidence() {
    let facts = Facts {
        write_off: Some(Decimal::ZERO),
        pooled: Some(dec!(0.00000989)),
        min_unchanged: None,
        unsellable: Some(false),
        within_charge: Some(false),
        ..covered()
    };
    let Ok(Decision::Write(row)) = decide(&facts, &request(None)) else {
        panic!()
    };
    assert_eq!(
        (row.write_off, row.pooled, row.covered),
        (Decimal::ZERO, dec!(0.00000989), None)
    );
}

/// Each refusal, first in order: flipping it alone on a valid close refuses
/// with it, and flipping it together with every later one still refuses
/// with it.
#[test]
fn refusals_come_in_their_order() {
    type Flip = fn(&mut Facts, &mut DustClose<'static>);
    let flips: [(&str, Flip); 22] = [
        ("Ledger(NoAccountingRow)", |f, _| f.venue_known = false),
        ("NotFound", |f, _| f.found = false),
        ("NoPartition", |f, _| f.partitioned = false),
        ("EmptyPartition", |f, _| f.positive = false),
        ("NoCohort", |f, _| f.cohort = false),
        ("ProvisionalFee", |f, _| f.fee_final = false),
        ("RecoveryState(\"orders_outstanding\")", |f, _| {
            f.recovery_state = Some("orders_outstanding".into())
        }),
        ("EntryNotSingle", |f, _| f.entry_orders = 2),
        ("EntryUnfilled", |f, _| f.entry_filled = false),
        ("OrderOpen", |f, _| f.order_open = true),
        ("UnrowedIntent", |f, _| f.unrowed_intent = true),
        ("IncompleteFills", |f, _| f.incomplete = true),
        ("UnexpectedAsset", |f, _| f.odd_asset = true),
        ("Suspended", |f, _| f.suspended = true),
        ("Deficit", |f, _| f.deficit = true),
        ("SoldMismatch", |f, _| f.sold_mismatch = true),
        ("NetUnrepresentable", |f, _| f.net_bounded = false),
        ("Conflict", |f, _| f.closed = true),
        ("ClockInvalid", |_, r| r.clock.verdict = ClockVerdict::Invalid),
        ("MinNotionalChanged", |f, _| f.min_unchanged = Some(false)),
        ("Sellable", |f, _| f.unsellable = Some(false)),
        ("LossAboveCharge", |f, _| f.within_charge = Some(false)),
    ];
    for (index, (expected, _)) in flips.iter().enumerate() {
        let (mut alone, mut alone_request) = (covered(), request(envelope()));
        (flips[index].1)(&mut alone, &mut alone_request);
        assert_eq!(refusal(&alone, &alone_request), *expected, "alone");
        let (mut all, mut all_request) = (covered(), request(envelope()));
        for (_, flip) in &flips[index..] {
            flip(&mut all, &mut all_request);
        }
        assert_eq!(refusal(&all, &all_request), *expected, "with every later one");
    }
    assert_eq!(refusal(&covered(), &request(None)), "EnvelopeMissing");
    for state in ["entry_unknown", "cancel_uncertain"] {
        let facts = Facts {
            recovery_state: Some(state.into()),
            ..covered()
        };
        assert_eq!(refusal(&facts, &request(envelope())), format!("RecoveryState({state:?})"));
    }
    for state in ["unprotected", "unresolved", "unresolved_locked"] {
        let facts = Facts {
            recovery_state: Some(state.into()),
            ..covered()
        };
        assert!(
            matches!(decide(&facts, &request(envelope())), Ok(Decision::Write(_))),
            "{state}"
        );
    }
    let unfit = Facts { price_fits: Some(false), ..covered() };
    assert_eq!(refusal(&unfit, &request(envelope())), "Ledger(Unrepresentable)");
    let none = Facts { entry_orders: 0, ..covered() };
    assert_eq!(refusal(&none, &request(envelope())), "EntryNotSingle");
    let negative = Some(Envelope {
        mark: Decimal::ZERO,
        min_notional: dec!(5),
    });
    assert!(refusal(&covered(), &request(negative)).starts_with("Ledger(InvalidEvidence"));
}

/// A closed leg replays only its own valid durable close: same D, R, W, last
/// fill and the leg's close time, verdict valid (SQL's `replays`); the stored
/// time and evidence, not the request's, whose clock and envelope are never
/// looked at. The leg's facts are checked first, as for a fresh close.
#[test]
fn a_durable_close_replays_or_conflicts() {
    let stored = Stored {
        close_at: at(4),
        min_notional: Some(dec!(5)),
        price: Some(dec!(65889.6444)),
        replays: true,
    };
    let closed = Facts {
        closed: true,
        stored: Some(stored.clone()),
        ..covered()
    };
    let mut invalid_clock = request(None);
    invalid_clock.clock.verdict = ClockVerdict::Invalid;
    let Ok(Decision::Replay(row)) = decide(&closed, &invalid_clock) else {
        panic!()
    };
    assert_eq!((row.close_at, row.write_off), (at(4), dec!(0.00007)));
    assert_eq!(
        row.covered,
        Some(Covered {
            min_notional: dec!(5),
            write_off_price: dec!(65889.6444)
        })
    );
    let differs = Facts {
        stored: Some(Stored { replays: false, ..stored.clone() }),
        ..closed.clone()
    };
    assert_eq!(refusal(&differs, &request(None)), "Conflict");
    let open_with_row = Facts { closed: false, ..closed.clone() };
    assert_eq!(refusal(&open_with_row, &request(None)), "Conflict");
    let closed_without_row = Facts { stored: None, ..closed.clone() };
    assert_eq!(refusal(&closed_without_row, &request(None)), "Conflict");
    let unsettled = Facts { incomplete: true, ..closed };
    assert_eq!(refusal(&unsettled, &request(None)), "IncompleteFills");
}

/// Predicates the schema already implies on valid rows (the leg foreign key
/// `venue_orders_leg` fixes an order's tenant, venue, scope and symbol from its
/// position; the fill foreign key fixes a fill's tenant from its order key)
/// stay explicit: a mutant dropping one is equivalent, so their presence is the
/// guard. The context takes no row lock: the writer's own lock owns the facts.
#[test]
fn dust_context_keeps_its_scope_predicates() {
    for predicate in [
        "(o.tenant_id, o.venue_id, o.account_scope, o.symbol, o.position_id, o.owner) = ($1, $2, $3, $4, $5, 'leg')",
        "(t.venue_id, t.account_scope, t.symbol, t.exchange_order_id, t.tenant_id)",
        "= (o.venue_id, o.account_scope, o.symbol, o.exchange_order_id, $1)",
        "(l.position_id, l.tenant_id, l.venue_id, l.account_scope, l.symbol) = ($5, $1, $2, $3, $4)",
    ] {
        assert!(CONTEXT.contains(predicate), "{predicate}");
    }
    let sql = CONTEXT.to_ascii_lowercase();
    for word in ["for update", "for share", "insert", "update ", "delete"] {
        assert!(!sql.contains(word), "{word}");
    }
}

/// The covered write-off's price is decoded only for a fresh write-off: a
/// price text finer than a `Decimal` never refuses a replay or an R = 0
/// close, and refuses a write-off that needs it. The written close time is
/// the request's at microseconds, as PostgreSQL stores it.
#[test]
fn only_a_fresh_write_off_decodes_its_price() {
    let fine = Some("65889.644400000000000000000000999".to_string());
    let sold_out = Facts {
        write_off: Some(Decimal::ZERO),
        pooled: Some(dec!(0.00000989)),
        price: fine.clone(),
        ..covered()
    };
    assert!(matches!(decide(&sold_out, &request(None)), Ok(Decision::Write(_))));
    let stored = Stored {
        close_at: at(4),
        min_notional: None,
        price: None,
        replays: true,
    };
    let closed = Facts {
        closed: true,
        stored: Some(stored),
        price: fine.clone(),
        ..covered()
    };
    assert!(matches!(decide(&closed, &request(None)), Ok(Decision::Replay(_))));
    let write_off = Facts { price: fine, ..covered() };
    assert_eq!(refusal(&write_off, &request(envelope())), "Ledger(Unrepresentable)");
    let mut fine_time = request(envelope());
    fine_time.close_at = at(6) + chrono::TimeDelta::nanoseconds(123_456_789);
    let Ok(Decision::Write(row)) = decide(&covered(), &fine_time) else {
        panic!()
    };
    assert_eq!(row.close_at, at(6) + chrono::TimeDelta::microseconds(123_456));
}

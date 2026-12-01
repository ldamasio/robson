use chrono::{Duration, TimeZone};
use proptest::prelude::*;
use rust_decimal_macros::dec;

use super::*;

fn at(day: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, day, 12, 0, 0).unwrap()
}

fn november() -> Range<DateTime<Utc>> {
    Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap()
        ..Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap()
}

fn december() -> Range<DateTime<Utc>> {
    Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap()
        ..Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap()
}

fn partition(q: Decimal, c: Decimal, b: Decimal, x: Decimal) -> Option<LegPartition> {
    Some(LegPartition {
        gross: q,
        cost: c,
        base_fee: b,
        base_fee_final: true,
        executable: x,
    })
}

fn sell(trade_time: DateTime<Utc>, qty: Decimal, price: Decimal, commission: Decimal) -> Fill {
    Fill { trade_time, qty, price, commission }
}

fn leg(
    partition: Option<LegPartition>,
    sells: &[Fill],
    close: Option<LegClose>,
) -> LegEconomics<'_> {
    LegEconomics {
        partition,
        entry_filled_at: at(2),
        sells,
        close,
    }
}

fn closed(day: u32, write_off: Decimal) -> Option<LegClose> {
    Some(LegClose { at: at(day), write_off })
}

/// Distinguishing control 1: an unsold entry charges −(Q − X) × VWAP, never
/// −C; a partial exit adds only its E3; the close charges R alone.
#[test]
fn open_leg_month_net_is_realized_only() {
    let p = partition(dec!(10), dec!(1000), dec!(0.1), dec!(9));
    let unsold = leg_month_net(&leg(p, &[], None), &november());
    assert_eq!(unsold, Ok(dec!(-100)));

    let sells = [sell(at(5), dec!(2), dec!(120), dec!(1))];
    assert_eq!(leg_month_net(&leg(p, &sells, None), &november()), Ok(dec!(-61)));

    let net = leg_month_net(&leg(p, &sells, closed(9, dec!(7))), &november());
    assert_eq!(net, Ok(dec!(-761)));
    assert_eq!(net, Ok(dec!(240) - dec!(1) - dec!(1000)));
}

/// Distinguishing control 2: the one division per leg-month rounds toward
/// the larger charge; a leg whose whole life is in the month costs exactly C.
#[test]
fn leg_month_charge_rounds_up_once_and_closed_cost_is_exact() {
    let p = partition(dec!(3), dec!(1), dec!(1), dec!(2));
    let unsold = leg_month_net(&leg(p, &[], None), &november());
    assert_eq!(unsold, Ok(dec!(-0.3333333333333333333333333334)));

    let one = [sell(at(5), dec!(1), dec!(1), dec!(0))];
    let partial = leg_month_net(&leg(p, &one, None), &november());
    assert_eq!(partial, Ok(dec!(0.3333333333333333333333333333)));

    let all = [sell(at(5), dec!(2), dec!(1), dec!(0))];
    assert_eq!(leg_month_net(&leg(p, &all, None), &november()), Ok(dec!(1)));
}

/// v16 §3.7.2 worked examples (entry 73,284.01, f = 0.001, AF 65,889.6444).
#[test]
fn worked_examples_match_to_the_digit() {
    let entry = dec!(73284.01);
    let af = dec!(65889.6444);
    let to_digit = |net: Decimal| net.round_dp(7);

    // (a) X > 0, protected, partial stop, write-off close.
    let a = partition(dec!(0.00011), dec!(8.0612411), dec!(0.00000011), dec!(0.0001));
    let stop = [sell(at(5), dec!(0.00003), af, dec!(0.0019767))];
    let net = leg_month_net(&leg(a, &stop, closed(6, dec!(0.00007))), &november()).unwrap();
    assert_eq!(net, dec!(-6.086528468));
    assert_eq!(to_digit(net), dec!(-6.0865285));

    // (b) Not protectable; the flatten sells X.
    let b = partition(dec!(0.00008), dec!(5.8627208), dec!(0.00000008), dec!(0.00007));
    let flatten = [sell(at(3), dec!(0.00007), entry, dec!(0.0051299))];
    let net = leg_month_net(&leg(b, &flatten, closed(3, dec!(0))), &november());
    assert_eq!(net, Ok(dec!(-0.7379700)));

    // (c) Not protectable and not sellable: R = X is written off.
    let net = leg_month_net(&leg(b, &[], closed(3, dec!(0.00007))), &november());
    assert_eq!(net, Ok(dec!(-5.8627208)));
}

/// X = 0: the whole net acquisition is entry dust, W = N, so the month
/// charges exactly C.
#[test]
fn zero_executable_pools_all_net_acquisition() {
    let p = partition(dec!(0.00008), dec!(5.8627208), dec!(0.00000008), dec!(0));
    let net = leg_month_net(&leg(p, &[], None), &november());
    assert_eq!(net, Ok(dec!(-5.8627208)));
    let net = leg_month_net(&leg(p, &[], closed(4, dec!(0))), &november());
    assert_eq!(net, Ok(dec!(-5.8627208)));
}

/// A negative net smaller than the finest unit floors to −1e-28, never to
/// zero (a truncated quotient of 0 still rounds toward the larger charge).
#[test]
fn negative_sub_unit_net_floors_below_zero() {
    let p = partition(dec!(3), dec!(0.0000000000000000000000000001), dec!(1), dec!(2));
    let net = leg_month_net(&leg(p, &[], None), &november());
    assert_eq!(net, Ok(dec!(-0.0000000000000000000000000001)));
}

#[test]
fn provisional_fee_never_yields_canonical_net() {
    let mut p = partition(dec!(10), dec!(1000), dec!(0.1), dec!(9)).unwrap();
    p.base_fee_final = false;
    let sells = [sell(at(5), dec!(9), dec!(120), dec!(1))];
    for close in [None, closed(9, dec!(0))] {
        let net = leg_month_net(&leg(Some(p), &sells, close), &november());
        assert_eq!(net, Err(NetRefusal::ProvisionalFee));
    }
}

#[test]
fn deficit_or_missing_facts_refuses_net() {
    let p = partition(dec!(10), dec!(1000), dec!(0.1), dec!(9));
    let month = november();
    assert_eq!(leg_month_net(&leg(None, &[], None), &month), Err(NetRefusal::NoPartition));

    let oversold = [sell(at(5), dec!(9.5), dec!(120), dec!(1))];
    assert_eq!(leg_month_net(&leg(p, &oversold, None), &month), Err(NetRefusal::Deficit));
    let sold = [sell(at(5), dec!(5), dec!(120), dec!(1))];
    let net = leg_month_net(&leg(p, &sold, closed(9, dec!(5))), &month);
    assert_eq!(net, Err(NetRefusal::Deficit));
    let net = leg_month_net(&leg(p, &sold, closed(9, dec!(3))), &month);
    assert_eq!(net, Err(NetRefusal::InconsistentClose));

    let negative_dust = partition(dec!(10), dec!(1000), dec!(1.1), dec!(9));
    assert_eq!(leg_month_net(&leg(negative_dust, &[], None), &month), Err(NetRefusal::Invalid));
    for (q, c) in [(dec!(0), dec!(1000)), (dec!(10), dec!(0))] {
        let p = partition(q, c, dec!(0), dec!(0));
        assert_eq!(leg_month_net(&leg(p, &[], None), &month), Err(NetRefusal::Invalid));
    }
    let bad = [
        sell(at(5), dec!(0), dec!(120), dec!(0)),
        sell(at(5), dec!(1), dec!(0), dec!(0)),
        sell(at(5), dec!(1), dec!(120), dec!(-0.1)),
    ];
    for fill in bad {
        let net = leg_month_net(&leg(p, &[fill], None), &month);
        assert_eq!(net, Err(NetRefusal::Invalid));
    }
    let net = leg_month_net(&leg(p, &[], closed(9, dec!(-1))), &month);
    assert_eq!(net, Err(NetRefusal::Invalid));
}

/// Every refusal holds for the leg as a whole, whatever month is read: an
/// out-of-domain amount, an invalid fill dated in another month, and a close
/// that leaves X unaccounted (R = 0 included, closed in another month too).
#[test]
fn refusals_hold_across_months_and_signs() {
    let month = november();
    for (q, c, b, x) in [
        (dec!(10), dec!(1000), dec!(-1), dec!(9)),
        (dec!(10), dec!(1000), dec!(0.1), dec!(-1)),
        (dec!(10), dec!(-1000), dec!(0.1), dec!(9)),
    ] {
        let p = partition(q, c, b, x);
        assert_eq!(leg_month_net(&leg(p, &[], None), &month), Err(NetRefusal::Invalid));
    }
    let p = partition(dec!(10), dec!(1000), dec!(0.1), dec!(9));
    let bad = [
        sell(at(5), dec!(-1), dec!(120), dec!(0)),
        sell(at(5), dec!(1), dec!(-120), dec!(0)),
        sell(at(5) + Duration::days(30), dec!(0), dec!(120), dec!(0)),
    ];
    for fill in bad {
        let net = leg_month_net(&leg(p, &[fill], None), &month);
        assert_eq!(net, Err(NetRefusal::Invalid));
    }
    for day in [9, 35] {
        let close = Some(LegClose {
            at: at(1) + Duration::days(day - 1),
            write_off: dec!(0),
        });
        let net = leg_month_net(&leg(p, &[], close), &month);
        assert_eq!(net, Err(NetRefusal::InconsistentClose));
    }
}

/// Events are dated by the month's half-open range: the boundary instant
/// belongs to the later month, and each month sums only its own events.
#[test]
fn events_are_dated_in_their_half_open_month() {
    let p = partition(dec!(10), dec!(1000), dec!(0.1), dec!(9));
    let boundary = december().start;
    let mut l = leg(p, &[], None);
    l.entry_filled_at = boundary;
    assert_eq!(leg_month_net(&l, &november()), Ok(dec!(0)));
    assert_eq!(leg_month_net(&l, &december()), Ok(dec!(-100)));

    let sells = [
        sell(boundary - Duration::microseconds(1), dec!(2), dec!(120), dec!(1)),
        sell(boundary, dec!(3), dec!(110), dec!(1)),
    ];
    let l = leg(p, &sells, Some(LegClose { at: boundary, write_off: dec!(4) }));
    // November: E1 + E2 and the first sell, k = 1 + 2. December: the sell
    // at the boundary and the close, k = 3 + 4.
    assert_eq!(leg_month_net(&l, &november()), Ok(dec!(-61)));
    assert_eq!(leg_month_net(&l, &december()), Ok(dec!(-371)));
    let lifetime = dec!(240) + dec!(330) - dec!(2) - dec!(1000);
    assert_eq!(dec!(-61) + dec!(-371), lifetime);
}

/// The cohort sums each leg's floored net exactly, in any order; one leg
/// without a net refuses the month, by its index; a sum finer than a
/// `Decimal` holds is floored once more, toward the lower net.
#[test]
fn cohort_month_net_sums_exactly_and_refuses_whole() {
    let open = partition(dec!(10), dec!(1000), dec!(0.1), dec!(9));
    let third = partition(dec!(3), dec!(1), dec!(1), dec!(2));
    let sells = [sell(at(5), dec!(2), dec!(120), dec!(1))];
    let legs = [leg(open, &sells, None), leg(third, &[], None)];
    let net = cohort_month_net(&legs, &november());
    assert_eq!(net, Ok(dec!(-61.333333333333333333333333334)));
    let reversed = [legs[1], legs[0]];
    assert_eq!(cohort_month_net(&reversed, &november()), net);
    assert_eq!(cohort_month_net(&[], &november()), Ok(Decimal::ZERO));

    let finer = [leg(open, &[], None), leg(third, &[], None)];
    assert_eq!(cohort_month_net(&finer, &november()), Ok(dec!(-100.33333333333333333333333334)));
    // 9 + 1e-28 holds 29 digits a `Decimal` cannot: floored to 9, never up.
    let nine = partition(dec!(1), dec!(1), dec!(0), dec!(1));
    let nine_sells = [sell(at(5), dec!(1), dec!(10), dec!(0))];
    let tiny = partition(dec!(1), dec!(0.0000000000000000000000000001), dec!(0), dec!(1));
    let tiny_sells = [sell(
        at(5),
        dec!(1),
        dec!(0.0000000000000000000000000002),
        dec!(0),
    )];
    let fine = [leg(nine, &nine_sells, None), leg(tiny, &tiny_sells, None)];
    assert_eq!(leg_month_net(&fine[1], &november()), Ok(dec!(0.0000000000000000000000000001)));
    assert_eq!(cohort_month_net(&fine, &november()), Ok(dec!(9)));
    let huge = partition(dec!(1), dec!(1), dec!(0), dec!(1));
    let huge_sells = [sell(at(5), dec!(1), Decimal::MAX, dec!(0))];
    let overflow = [leg(huge, &huge_sells, None), leg(huge, &huge_sells, None)];
    assert_eq!(cohort_month_net(&overflow, &november()), Err(CohortRefusal::Overflow));

    let provisional = LegPartition { base_fee_final: false, ..open.unwrap() };
    let refused = [legs[0], legs[1], leg(Some(provisional), &[], None)];
    assert_eq!(
        cohort_month_net(&refused, &november()),
        Err(CohortRefusal::Leg(2, NetRefusal::ProvisionalFee))
    );
    let first = [leg(None, &[], None), legs[0]];
    assert_eq!(
        cohort_month_net(&first, &november()),
        Err(CohortRefusal::Leg(0, NetRefusal::NoPartition))
    );
}

fn amount(max_units: u64, scale: u32) -> impl Strategy<Value = Decimal> {
    (1..=max_units).prop_map(move |units| Decimal::new(units as i64, scale))
}

prop_compose! {
    /// A leg closed in November: Q = B + D + X, X = Σ q_j + R, with any
    /// cost, prices and fees.
    fn closed_leg()(
        (b, d) in (0_u64..=500, 0_u64..=500),
        sold in prop::collection::vec(1_u64..=4_000, 0..=4),
        r in 0_u64..=2_000,
        cost in amount(2_000_000_000, 4),
        prices in prop::collection::vec(amount(10_000_000_000, 2), 4),
        fees in prop::collection::vec(0_u64..=100_000, 4),
        days in prop::collection::vec(2_u32..=29, 4),
    ) -> (LegPartition, Vec<Fill>, Decimal) {
        let unit = |n: u64| Decimal::new(n as i64, 8);
        let x = sold.iter().sum::<u64>() + r;
        let partition = LegPartition {
            gross: unit(b + d + x + 1),
            cost,
            base_fee: unit(b),
            base_fee_final: true,
            executable: unit(x + 1),
        };
        let fills = sold
            .iter()
            .zip(prices.iter().zip(fees.iter().zip(&days)))
            .map(|(q, (p, (fee, day)))| sell(at(*day), unit(*q), *p, Decimal::new(*fee as i64, 6)))
            .collect();
        (partition, fills, unit(r + 1))
    }
}

proptest! {
    /// E1 + E2 + ΣE3 + E4 of a leg whose whole life is in the month equals
    /// its exact cash delta Σ q_j p_j − Σ fee_j − C; across two months the
    /// sum never exceeds it and loses at most the two roundings.
    #[test]
    fn e1_to_e4_equal_the_cash_delta(
        (partition, fills, write_off) in closed_leg(),
        split in 2_u32..=29,
    ) {
        let cash: Decimal = fills.iter().map(|f| f.qty * f.price - f.commission).sum::<Decimal>()
            - partition.cost;
        let close = Some(LegClose { at: at(30), write_off });
        let leg = LegEconomics { partition: Some(partition), entry_filled_at: at(1), sells: &fills, close };
        prop_assert_eq!(leg_month_net(&leg, &november()), Ok(cash));

        let early = november().start..at(split);
        let late = at(split)..november().end;
        let both = leg_month_net(&leg, &early).unwrap() + leg_month_net(&leg, &late).unwrap();
        prop_assert!(both <= cash);
        prop_assert!(cash - both <= dec!(0.00000000000001));
    }
}

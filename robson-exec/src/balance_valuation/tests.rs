use proptest::prelude::*;
use robson_domain::{latent_risk_per_unit_at_trigger, Price, RiskConfig, Side};
use rust_decimal_macros::dec;

use super::*;

fn december() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 1).unwrap()
}

fn november() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 11, 1).unwrap()
}

/// v16 §3.8.3's leg at admission: P_ref 73,284.01, f 0.001, gap 10 bps,
/// trigger 65,955.60, S = X = G 0.0001, Q 0.00011 bought at P_ref, R̂ 0.00008,
/// a 6.7521 (as printed), settled and protected at the initial trigger.
fn example() -> OpenLeg {
    OpenLeg {
        position_id: Uuid::from_u128(1),
        symbol: "BTCUSDT".into(),
        cohort_month: Some(december()),
        recovery_state: None,
        partition: Some(Partition {
            gross: dec!(0.00011),
            cost: dec!(0.00011) * dec!(73284.01),
            executable: dec!(0.0001),
        }),
        consumed: Decimal::ZERO,
        terms: Terms {
            taker_bps: dec!(10),
            gap_bps: dec!(10),
            remainder_reserve: dec!(0.00008),
            admission_charge: dec!(6.7521),
        },
        entry_terminal: true,
        never_executed: false,
        target_trigger: dec!(65955.60),
        stop_triggers: vec![dec!(65955.60)],
    }
}

const MARK: Decimal = dec!(80000);

fn value(legs: &[OpenLeg]) -> Result<Valuation, ValuationRefusal> {
    value_open_legs(legs, december(), &[("BTCUSDT", MARK)])
}

fn one(leg: OpenLeg) -> LegValue {
    value(&[leg]).unwrap().legs.remove(0)
}

fn latent(leg: OpenLeg) -> Decimal {
    one(leg).latent.unwrap()
}

fn refusal(leg: OpenLeg) -> LegRefusal {
    match value(&[leg]) {
        Err(ValuationRefusal::Leg(_, reason)) => reason,
        other => panic!("expected a leg refusal, got {other:?}"),
    }
}

#[test]
fn the_admission_example_reprices_to_its_charge() {
    let leg = example();
    let dust_charge = (dec!(0.00011) - dec!(0.0001)) * dec!(73284.01);
    assert_eq!(latent(leg.clone()), dec!(6.019254305888));
    assert_eq!(latent(leg.clone()) + dust_charge, dec!(6.752094405888));
    assert_eq!((latent(leg) + dust_charge).round_dp(4), dec!(6.7521));
    // The reserve alone: a trigger far in profit leaves fees and reserve, and
    // with no fee the reserve is R̂ × AF.
    let mut free = example();
    free.terms.taker_bps = Decimal::ZERO;
    free.target_trigger = dec!(80000);
    free.stop_triggers.clear();
    assert_eq!(latent(free), dec!(0.00008) * dec!(80000) * dec!(0.999));
}

#[test]
fn a_trigger_in_profit_charges_fees_and_reserve_only() {
    let mut leg = example();
    leg.target_trigger = dec!(100000);
    leg.stop_triggers = vec![dec!(100000)];
    let af = dec!(100000) * dec!(0.999);
    let fees = dec!(0.001) * (dec!(73284.01) + af);
    let expected = dec!(0.0001) * fees + dec!(0.00008) * af * dec!(0.999);
    assert_eq!(latent(leg), expected);
}

#[test]
fn the_reserve_never_exceeds_the_remainder() {
    let mut leg = example();
    leg.consumed = dec!(0.00005);
    let af = dec!(65955.60) * dec!(0.999);
    let g = dec!(0.00005);
    let expected =
        g * (dec!(73284.01) - af) + g * dec!(0.001) * (dec!(73284.01) + af) + g * af * dec!(0.999);
    let value = one(leg);
    assert_eq!(value.governed, g);
    assert_eq!(value.latent, Some(expected));
}

#[test]
fn the_highest_charge_over_live_stops_counts() {
    // A raised target with the old stop still live: the old, lower trigger
    // prices the larger loss.
    let mut raised = example();
    raised.target_trigger = dec!(70000);
    let mut old = example();
    old.target_trigger = dec!(65955.60);
    assert_eq!(latent(raised.clone()), latent(old));
    let mut target_only = raised.clone();
    target_only.stop_triggers.clear();
    assert!(latent(target_only) < latent(raised));
    // In profit the fee and reserve rise with the trigger: a live stop above
    // the target then prices higher.
    let mut above = example();
    above.target_trigger = dec!(90000);
    above.stop_triggers = vec![dec!(95000)];
    let mut at_stop = example();
    at_stop.target_trigger = dec!(95000);
    at_stop.stop_triggers.clear();
    assert_eq!(latent(above.clone()), latent(at_stop));
    above.stop_triggers.clear();
    assert!(latent(above.clone()) < latent(at_stop_of(95000)));
}

fn at_stop_of(trigger: i64) -> OpenLeg {
    let mut leg = example();
    leg.target_trigger = Decimal::from(trigger);
    leg.stop_triggers.clear();
    leg
}

#[test]
fn an_entry_in_flight_keeps_its_charge() {
    let a = dec!(6.7521);
    // No partition: the charge alone, no mark needed.
    let mut unfilled = example();
    unfilled.partition = None;
    unfilled.entry_terminal = false;
    let value = value_open_legs(&[unfilled], december(), &[]).unwrap();
    assert_eq!(value.latent, a);
    assert!(value.legs[0].in_flight);
    // Not sent yet (no entry order).
    let mut unsent = example();
    unsent.partition = None;
    unsent.entry_terminal = false;
    assert_eq!(latent(unsent), a);
    // Terminal without a partition, not proven never executed: still a.
    let mut unproven = example();
    unproven.partition = None;
    assert_eq!(latent(unproven), a);
    // Unknown with a partition: the larger of a and λ, both ways.
    let mut unknown = example();
    unknown.recovery_state = Some(RecoveryState::EntryUnknown);
    assert_eq!(latent(unknown.clone()), a);
    unknown.terms.admission_charge = dec!(1);
    assert_eq!(latent(unknown), dec!(6.019254305888));
    // A live entry with a partition, its λ above a.
    let mut live = example();
    live.entry_terminal = false;
    live.terms.admission_charge = dec!(2);
    assert_eq!(latent(live.clone()), dec!(6.019254305888));
    live.terms.admission_charge = dec!(7);
    assert_eq!(latent(live), dec!(7));
    // Settled: λ, never a.
    assert_eq!(latent(example()), dec!(6.019254305888));
}

#[test]
fn a_leg_that_never_executed_owes_nothing() {
    let mut nothing = example();
    nothing.partition = None;
    nothing.never_executed = true;
    let value = value_open_legs(&[nothing.clone()], december(), &[]).unwrap();
    assert_eq!(value.latent, Decimal::ZERO);
    assert!(!value.legs[0].in_flight);
    // Its state still saying the entry is unknown keeps the charge.
    nothing.recovery_state = Some(RecoveryState::EntryUnknown);
    assert_eq!(value_open_legs(&[nothing], december(), &[]).unwrap().latent, dec!(6.7521));
}

#[test]
fn the_month_is_named_by_its_first_day() {
    let second = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
    assert_eq!(
        value_open_legs(&[example()], second, &[("BTCUSDT", MARK)]),
        Err(ValuationRefusal::Month(second))
    );
}

#[test]
fn overlapping_states_take_the_largest_figure() {
    // Unresolved and in flight at once: G × mark (8) above a (1) and λ.
    let mut both = example();
    both.recovery_state = Some(RecoveryState::Unresolved);
    both.entry_terminal = false;
    both.terms.admission_charge = dec!(1);
    let value = one(both.clone());
    assert!(value.in_flight && value.unresolved);
    assert_eq!(value.latent, Some(dec!(8)));
    // And a above both.
    both.terms.admission_charge = dec!(9);
    assert_eq!(latent(both), dec!(9));
}

#[test]
fn an_unresolved_remainder_counts_at_full_mark_notional() {
    for state in [RecoveryState::Unresolved, RecoveryState::UnresolvedLocked] {
        let mut leg = example();
        leg.recovery_state = Some(state);
        assert_eq!(latent(leg.clone()), dec!(0.0001) * MARK);
        let low = value_open_legs(&[leg], december(), &[("BTCUSDT", dec!(1000))]).unwrap();
        assert_eq!(low.latent, dec!(6.019254305888));
        assert!(low.legs[0].unresolved);
    }
    for state in [
        RecoveryState::Unprotected,
        RecoveryState::OrdersOutstanding,
        RecoveryState::CancelUncertain,
    ] {
        let mut leg = example();
        leg.recovery_state = Some(state);
        assert_eq!(latent(leg), dec!(6.019254305888));
    }
}

#[test]
fn a_carried_leg_has_no_latent_here() {
    let mut carried = example();
    carried.cohort_month = Some(november());
    let mut unborn = example();
    unborn.position_id = Uuid::from_u128(2);
    unborn.cohort_month = None;
    let value = value(&[carried, unborn]).unwrap();
    assert_eq!(value.legs[0].latent, None);
    assert_eq!(value.legs[1].latent, Some(dec!(6.019254305888)));
    assert_eq!(value.latent, dec!(6.019254305888));
    assert_eq!(value.marked_inventory, dec!(16));
    let mut ahead = example();
    ahead.cohort_month = NaiveDate::from_ymd_opt(2027, 1, 1);
    assert_eq!(refusal(ahead), LegRefusal::CohortAhead);
}

#[test]
fn unrealized_and_inventory_are_marked() {
    let value = value(&[example()]).unwrap();
    assert_eq!(value.marked_inventory, dec!(8));
    assert_eq!(value.unrealized, dec!(0.0001) * (MARK - dec!(73284.01)));
    let low = value_open_legs(&[example()], december(), &[("BTCUSDT", dec!(70000))]).unwrap();
    assert_eq!(low.unrealized, dec!(0.0001) * (dec!(70000) - dec!(73284.01)));
}

#[test]
fn a_deficit_refuses() {
    let mut leg = example();
    leg.consumed = dec!(0.00010001);
    assert_eq!(refusal(leg), LegRefusal::Deficit);
    let mut unpartitioned = example();
    unpartitioned.partition = None;
    unpartitioned.consumed = dec!(0.00000001);
    assert_eq!(refusal(unpartitioned), LegRefusal::Deficit);
}

#[test]
fn an_empty_remainder_needs_no_mark_and_no_division() {
    let mut sold = example();
    sold.consumed = dec!(0.0001);
    let value = value_open_legs(&[sold], december(), &[]).unwrap();
    assert_eq!(value.legs[0].governed, Decimal::ZERO);
    assert_eq!(value.latent, Decimal::ZERO);
    let mut nothing = example();
    nothing.partition = Some(Partition {
        gross: Decimal::ZERO,
        cost: Decimal::ZERO,
        executable: Decimal::ZERO,
    });
    let value = value_open_legs(&[nothing], december(), &[]).unwrap();
    assert_eq!((value.latent, value.unrealized), (Decimal::ZERO, Decimal::ZERO));
}

#[test]
fn marks_are_required_positive_and_single() {
    assert_eq!(
        value_open_legs(&[example()], december(), &[]),
        Err(ValuationRefusal::Leg(Uuid::from_u128(1), LegRefusal::NoMark))
    );
    assert_eq!(
        value_open_legs(&[example()], december(), &[("BTCUSDT", Decimal::ZERO)]),
        Err(ValuationRefusal::Leg(Uuid::from_u128(1), LegRefusal::NoMark))
    );
    assert_eq!(
        value_open_legs(&[example()], december(), &[("ETHUSDT", MARK)]),
        Err(ValuationRefusal::Leg(Uuid::from_u128(1), LegRefusal::NoMark))
    );
    assert_eq!(
        value_open_legs(&[example()], december(), &[("BTCUSDT", MARK), ("BTCUSDT", MARK)]),
        Err(ValuationRefusal::DuplicateMark("BTCUSDT".into()))
    );
}

#[test]
fn amounts_outside_the_domain_refuse() {
    let cases: [fn(&mut OpenLeg); 8] = [
        |l| l.terms.taker_bps = dec!(10000),
        |l| l.terms.gap_bps = dec!(-1),
        |l| l.terms.remainder_reserve = dec!(-0.00000001),
        |l| l.terms.admission_charge = Decimal::ZERO,
        |l| l.target_trigger = Decimal::ZERO,
        |l| l.stop_triggers = vec![dec!(-1)],
        |l| l.consumed = dec!(-0.00000001),
        |l| l.partition.as_mut().unwrap().executable = dec!(0.00012),
    ];
    for break_it in cases {
        let mut leg = example();
        break_it(&mut leg);
        assert_eq!(refusal(leg), LegRefusal::Invalid);
    }
}

#[test]
fn rounding_is_conservative_once() {
    // v = 1/3: latent rounds up, unrealized and inventory down.
    let mut leg = example();
    leg.partition = Some(Partition {
        gross: dec!(3),
        cost: dec!(1),
        executable: dec!(3),
    });
    leg.terms.taker_bps = Decimal::ZERO;
    leg.terms.remainder_reserve = Decimal::ZERO;
    leg.target_trigger = dec!(0.001);
    leg.stop_triggers.clear();
    let value = value_open_legs(&[leg], december(), &[("BTCUSDT", dec!(0.1))]).unwrap();
    // λ = 3 × (1/3 − 0.000999) = 0.997003 exactly; G × (0.1 − 1/3) = −0.7.
    assert_eq!(value.latent, dec!(0.997003));
    assert_eq!(value.unrealized, dec!(-0.7));
    let mut repeating = example();
    repeating.partition = Some(Partition {
        gross: dec!(3),
        cost: dec!(1),
        executable: dec!(1),
    });
    repeating.terms.taker_bps = Decimal::ZERO;
    repeating.terms.remainder_reserve = Decimal::ZERO;
    repeating.target_trigger = dec!(0.001);
    repeating.stop_triggers.clear();
    let value = value_open_legs(&[repeating], december(), &[("BTCUSDT", dec!(0.1))]).unwrap();
    // λ = 1/3 − 0.000999 = 0.332334333…; unrealized = 0.1 − 1/3 = −0.2333…
    assert_eq!(value.latent, dec!(0.3323343333333333333333333334));
    assert_eq!(value.unrealized, dec!(-0.2333333333333333333333333334));
}

#[test]
fn totals_round_in_the_same_direction() {
    // Three legs whose rounded latents sum finer than a Decimal holds.
    let leg = |id: u128| {
        let mut leg = example();
        leg.position_id = Uuid::from_u128(id);
        leg.partition = Some(Partition {
            gross: dec!(3),
            cost: dec!(100),
            executable: dec!(1),
        });
        leg.terms.taker_bps = Decimal::ZERO;
        leg.terms.remainder_reserve = Decimal::ZERO;
        leg.target_trigger = dec!(0.001);
        leg.stop_triggers.clear();
        leg
    };
    let legs = [leg(1), leg(2), leg(3)];
    let value = value_open_legs(&legs, december(), &[("BTCUSDT", dec!(1))]).unwrap();
    assert_eq!(value.legs[0].latent, Some(dec!(33.332334333333333333333333334)));
    assert_eq!(value.legs[0].unrealized, dec!(-32.333333333333333333333333334));
    // 3 × each needs 27 places and does not fit there: one more rounding at 26.
    assert_eq!(value.latent, dec!(99.99700300000000000000000001));
    assert_eq!(value.unrealized, dec!(-97.00000000000000000000000001));
}

#[test]
fn an_unrepresentable_total_refuses() {
    // Each leg's inventory fits; their sum does not.
    let big = |id: u128| {
        let mut leg = example();
        leg.position_id = Uuid::from_u128(id);
        leg.cohort_month = Some(november());
        leg.partition = Some(Partition {
            gross: dec!(1),
            cost: dec!(1),
            executable: dec!(1),
        });
        leg
    };
    let half = Decimal::MAX / dec!(2) + dec!(1);
    let refused = value_open_legs(&[big(1), big(2)], december(), &[("BTCUSDT", half)]);
    assert_eq!(refused, Err(ValuationRefusal::Unrepresentable));
}

#[test]
fn the_governed_quantity_is_exact_or_refused() {
    // X = Q = 8 less 1e-28 consumed: G = 7.9999999999999999999999999999 needs
    // 29 digits. A quantity is never rounded, own or carried.
    for cohort in [Some(december()), Some(november())] {
        let mut leg = example();
        leg.cohort_month = cohort;
        leg.partition = Some(Partition {
            gross: dec!(8),
            cost: dec!(8),
            executable: dec!(8),
        });
        leg.consumed = dec!(0.0000000000000000000000000001);
        let refused = value_open_legs(&[leg], december(), &[("BTCUSDT", MARK)]);
        assert_eq!(
            refused,
            Err(ValuationRefusal::Leg(Uuid::from_u128(1), LegRefusal::Unrepresentable))
        );
    }
    let mut fits = example();
    fits.partition = Some(Partition {
        gross: dec!(8),
        cost: dec!(8),
        executable: dec!(8),
    });
    fits.consumed = dec!(0.000000000000000000000000001);
    assert_eq!(one(fits).governed, dec!(7.999999999999999999999999999));
}

#[test]
fn an_unrepresentable_value_refuses() {
    let mut leg = example();
    leg.partition = Some(Partition {
        gross: Decimal::MAX,
        cost: Decimal::MAX,
        executable: Decimal::MAX,
    });
    leg.terms.remainder_reserve = Decimal::ZERO;
    let refused = value_open_legs(&[leg], december(), &[("BTCUSDT", Decimal::MAX)]);
    assert_eq!(
        refused,
        Err(ValuationRefusal::Leg(Uuid::from_u128(1), LegRefusal::Unrepresentable))
    );
}

fn exact_amount() -> impl Strategy<Value = Decimal> {
    (1_i64..=2_000_000, 0_u32..=4).prop_map(|(n, scale)| Decimal::new(n, scale))
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// λ equals the domain's canonical latent price per unit times G, plus the
    /// reserve, wherever a `Decimal` holds every product exactly (v a whole
    /// cost per unit: C = Q × v).
    #[test]
    fn parity_with_the_domain_price(
        vwap in exact_amount(),
        trigger in exact_amount(),
        g in (1_i64..=10_000).prop_map(|n| Decimal::new(n, 4)),
        reserve in (0_i64..=20_000).prop_map(|n| Decimal::new(n, 4)),
        taker in 0_i64..=99,
        gap in 0_i64..=100,
    ) {
        let taker_bps = Decimal::from(taker);
        let gap_bps = Decimal::from(gap);
        let mut leg = example();
        leg.partition = Some(Partition { gross: g, cost: g * vwap, executable: g });
        leg.terms = Terms { taker_bps, gap_bps, remainder_reserve: reserve, admission_charge: dec!(1) };
        leg.target_trigger = trigger;
        leg.stop_triggers.clear();
        let config = RiskConfig::new(dec!(1000)).unwrap()
            .with_execution_costs(taker_bps / dec!(10000), gap_bps).unwrap();
        let per_unit = latent_risk_per_unit_at_trigger(
            &config, Side::Long, Price::new(vwap).unwrap(), Price::new(trigger).unwrap()).unwrap();
        let af = trigger * (Decimal::ONE - gap_bps / dec!(10000));
        let expected = g * per_unit + g.min(reserve) * af * (Decimal::ONE - taker_bps / dec!(10000));
        let got = value_open_legs(&[leg], december(), &[("BTCUSDT", vwap)]).unwrap();
        prop_assert_eq!(got.latent, expected);
    }
}

/// ADR-0056 step 8l-8b1: a product is summed exactly and rounded once, never
/// below the bound its decimal product rounds under.
#[test]
fn an_exact_sum_rounds_products_once() {
    let mut sum = ExactSum::new();
    sum.add_product(dec!(33.332334333333333333333333334), dec!(3));
    assert_eq!(sum.round_up(), Some(dec!(99.99700300000000000000000001)));
    assert!(dec!(33.332334333333333333333333334) * dec!(3) < dec!(99.99700300000000000000000001));
    sum.add(dec!(0.00000000000000000000000001));
    assert_eq!(sum.round_up(), Some(dec!(99.99700300000000000000000002)));
}

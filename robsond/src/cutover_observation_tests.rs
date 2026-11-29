#![cfg(all(test, feature = "postgres"))]
//! 8m-5a's O1 and O2 over synthetic receipts (no database, no venue): one
//! fixture domain whose wall is its tick plus a constant, so brackets agree
//! unless a test steps them. The owner's own receipt is exercised in
//! `venue_clock_owner/reads_tests.rs`.
use std::{collections::VecDeque, sync::Mutex};

use robson_connectors::binance::spot::SPOT_OPERATED_SYMBOL;
use robson_exec::{
    clock_records::RawClockCapture,
    venue_clock::{ClockDomain, TickCapture},
};
use rust_decimal_macros::dec;

use super::*;

const SECOND: i128 = 1_000_000_000;
/// The fixture process's epoch.
const EPOCH: Uuid = Uuid::from_u128(3);
/// Another process's epoch.
const OTHER: Uuid = Uuid::from_u128(4);
const UID: u64 = 354_937_868;
/// Odd, so ⌈u2 / 2⌉ and ⌊u2 / 2⌋ differ: u = 101_000_001 ns.
const U2: i128 = 202_000_001;
const U: i128 = 101_000_001;
/// The wall at the fixture domain's tick 0.
const WALL0: i128 = 1_794_614_400 * SECOND;
/// O1's send tick.
const T1: i128 = 100 * SECOND;
/// Send to receipt, off any microsecond, so floor and ceiling differ.
const TRIP: i128 = 300_000_007;

fn domain() -> ClockDomain {
    ClockDomain::new(Uuid::from_u128(1), -1, 7).unwrap()
}

/// A bracket of the fixture epoch around `tick`, its wall read at `tick`.
fn capture(tick: i128) -> RawClockCapture {
    let wall = WALL0 + tick;
    RawClockCapture {
        epoch: EPOCH,
        wall_seconds: (wall / SECOND) as i64,
        wall_nanoseconds: (wall % SECOND) as u32,
        domain: domain(),
        before_ns: tick - 10,
        after_ns: tick + 10,
    }
}

fn tick(ns: i128) -> TickCapture {
    TickCapture::new(domain(), (ns / SECOND) as i64, (ns % SECOND) as i64).unwrap()
}

fn wall(capture: &RawClockCapture) -> i128 {
    i128::from(capture.wall_seconds) * SECOND + i128::from(capture.wall_nanoseconds)
}

fn micros(ns: i128, up: bool) -> DateTime<Utc> {
    let micros = ns.div_euclid(1_000) + i128::from(up && ns.rem_euclid(1_000) != 0);
    DateTime::from_timestamp_micros(micros as i64).unwrap()
}

fn account(balances: &[(&str, Decimal, Decimal)]) -> SpotAccount {
    SpotAccount {
        uid: UID,
        can_trade: true,
        account_type: "SPOT".into(),
        permissions: vec!["SPOT".into()],
        balances: balances
            .iter()
            .map(|(asset, free, locked)| SpotAccountBalance {
                asset: (*asset).into(),
                free: *free,
                locked: *locked,
            })
            .collect(),
    }
}

/// The base at zero, the run's quote total, and an asset never read.
fn clean() -> Vec<(&'static str, Decimal, Decimal)> {
    vec![
        ("BTC", Decimal::ZERO, Decimal::ZERO),
        ("USDT", dec!(1800), dec!(5.12)),
        ("BNB", dec!(0.5), dec!(1)),
    ]
}

fn with_quote(free: Decimal, locked: Decimal) -> Vec<(&'static str, Decimal, Decimal)> {
    vec![
        ("BTC", Decimal::ZERO, Decimal::ZERO),
        ("USDT", free, locked),
    ]
}

/// One whole ACCOUNT receipt sent at `start` on sample `sample`, its
/// handoff just after the send and its EOF `TRIP` later.
fn receipt(start: i128, sample: u128, balances: &[(&str, Decimal, Decimal)]) -> ReadReceipt {
    ReadReceipt {
        read: Read::Closed(SpotPreparedRead::Account),
        generation: 1,
        sample: Some((Uuid::from_u128(sample), U2)),
        send: capture(start),
        handoff: tick(start + 20),
        receive: capture(start + TRIP),
        status: 200,
        body: ReadBody::Closed(SpotReadBody::Account(account(balances))),
    }
}

/// O2's send start whose bracket begins `gap` after O1's receipt bracket
/// ends.
fn o2_start(gap: i128) -> i128 {
    T1 + TRIP + 10 + gap + 10
}

/// The operated pair, as an example of an operator-configured pair.
fn operated() -> Symbol {
    Symbol::from_pair(SPOT_OPERATED_SYMBOL).unwrap()
}

fn expected(pair: &Symbol) -> Expected<'_> {
    Expected {
        uid: "354937868",
        quote_total: dec!(1805.12),
        epoch: EPOCH,
        pair,
    }
}

fn one(receipt: ReadReceipt) -> Result<Observation, ObservationRefusal> {
    observation(receipt, &expected(&operated()))
}

fn refusal(receipt: ReadReceipt) -> ObservationRefusal {
    one(receipt).unwrap_err()
}

fn both(o1: ReadReceipt, o2: ReadReceipt) -> Result<Observations, ObservationRefusal> {
    pair(one(o1)?, one(o2)?)
}

/// Two clean observations, O2's send `gap` after O1's receipt.
fn spaced(gap: i128) -> Result<Observations, ObservationRefusal> {
    both(receipt(T1, 1, &clean()), receipt(o2_start(gap), 2, &clean()))
}

#[test]
fn two_agreeing_observations_hand_over_o2s_cut_and_the_hull() {
    let (first, second) = (receipt(T1, 1, &clean()), receipt(o2_start(5 * SECOND), 2, &clean()));
    let (o1_send, o2_send, o2_receive) =
        (wall(&first.send), wall(&second.send), wall(&second.receive));
    let observations = both(first, second).unwrap();
    let Observations { o1, o2 } = &observations;
    assert_eq!((o1.u_ns, o2.u_ns), (101_000_001, 101_000_001), "u = ⌈u2 / 2⌉");
    assert_eq!((o1.sample_id, o2.sample_id), (Uuid::from_u128(1), Uuid::from_u128(2)));
    assert_eq!((o1.epoch_id, o2.epoch_id), (EPOCH, EPOCH));
    assert_eq!((o1.quote_total, o2.quote_total), (dec!(1805.12), dec!(1805.12)));
    // 8k-2's interval, stored outward as 8l-1 stores it: the cut and send
    // floored, the receipt and end ceiled.
    assert_eq!(o2.interval.start_ns, o2_send - U);
    assert_eq!(o2.interval.end_ns, o2_receive + U);
    assert_eq!(o2.observed.send_at, micros(o2_send, false));
    assert_eq!(o2.observed.receive_at, micros(o2_receive, true));
    assert_ne!(micros(o2_receive, true), micros(o2_receive, false));
    // The anchor's as_of is O2's send − u; its hull runs from O1's interval
    // start to O2's interval end.
    assert_eq!(observations.cut(), micros(o2_send - U, false));
    assert_eq!(observations.hull(), (micros(o1_send - U, false), micros(o2_receive + U, true)));
    // Migration 46's observation and hull CHECKs hold on what is handed over.
    let (start, end) = observations.hull();
    let o2 = &o2.observed;
    assert!(start <= o2.cut && o2.cut <= o2.send_at && o2.send_at <= o2.receive_at);
    assert!(o2.receive_at <= o2.end && end == o2.end);
}

#[test]
fn the_total_is_the_runs_within_a_cent() {
    for (free, locked) in [
        (dec!(1805.13), Decimal::ZERO),
        (dec!(1805.11), Decimal::ZERO),
        (Decimal::ZERO, dec!(1805.12)),
        (dec!(1805), dec!(0.1200000001)),
    ] {
        let observed = one(receipt(T1, 1, &with_quote(free, locked))).unwrap();
        assert_eq!(observed.quote_total, free + locked, "free + locked");
    }
    for (free, locked) in [
        (dec!(1805.131), Decimal::ZERO),
        (dec!(1805.109), Decimal::ZERO),
        (dec!(1800), dec!(5.131)),
        (Decimal::ZERO, Decimal::ZERO),
    ] {
        let refused = refusal(receipt(T1, 1, &with_quote(free, locked)));
        assert_eq!(refused, ObservationRefusal::Total, "{free} + {locked}");
        assert_eq!(refused.abandon_reason(), "observations_disagree");
    }
}

#[test]
fn another_uid_refuses() {
    let operated = operated();
    let other = Expected { uid: "354937869", ..expected(&operated) };
    let refused = observation(receipt(T1, 1, &clean()), &other).unwrap_err();
    assert_eq!(refused, ObservationRefusal::Uid);
    assert_eq!(refused.abandon_reason(), "observation_failed");
}

#[test]
fn the_base_asset_is_listed_once_at_zero() {
    let zero = ("BTC", Decimal::ZERO, Decimal::ZERO);
    let quote = ("USDT", dec!(1805.12), Decimal::ZERO);
    for balances in [
        vec![("BTC", dec!(0.00000001), Decimal::ZERO), quote],
        vec![("BTC", Decimal::ZERO, dec!(0.00000001)), quote],
        // Binance lists every asset, zero balances included: never zero-filled.
        vec![quote],
        vec![zero, zero, quote],
    ] {
        let refused = refusal(receipt(T1, 1, &balances));
        assert_eq!(refused, ObservationRefusal::Base, "{balances:?}");
        assert_eq!(refused.abandon_reason(), "observation_failed");
    }
}

#[test]
fn a_missing_repeated_or_negative_quote_row_refuses() {
    let base = ("BTC", Decimal::ZERO, Decimal::ZERO);
    for balances in [
        vec![base],
        vec![
            base,
            ("USDT", dec!(1805.12), Decimal::ZERO),
            ("USDT", Decimal::ZERO, Decimal::ZERO),
        ],
        vec![base, ("USDT", dec!(1806.12), dec!(-1))],
        vec![base, ("USDT", dec!(-1), dec!(1806.12))],
    ] {
        let refused = refusal(receipt(T1, 1, &balances));
        assert_eq!(refused, ObservationRefusal::Quote, "{balances:?}");
        assert_eq!(refused.abandon_reason(), "observation_failed");
    }
}

#[test]
fn only_one_whole_ok_account_answer_qualifies() {
    let mut cases = Vec::new();
    let mut failed = receipt(T1, 1, &clean());
    failed.status = 503;
    cases.push(failed);
    for read in [
        Read::Closed(SpotPreparedRead::OperatedOpenOrders),
        Read::Closed(SpotPreparedRead::OpenOrderLists),
        Read::Commission,
    ] {
        let mut other = receipt(T1, 1, &clean());
        other.read = read;
        cases.push(other);
    }
    let mut orders = receipt(T1, 1, &clean());
    orders.body = ReadBody::Closed(SpotReadBody::OpenOrders(Vec::new()));
    cases.push(orders);
    let mut kline = receipt(T1, 1, &clean());
    kline.body = ReadBody::Closed(SpotReadBody::Kline("[]".into()));
    cases.push(kline);
    for case in cases {
        let refused = refusal(case);
        assert_eq!(refused, ObservationRefusal::Partial);
        assert_eq!(refused.abandon_reason(), "observation_failed");
    }
}

#[test]
fn the_clock_evidence_is_the_receipts_own() {
    // u = 1 s and an EOF exactly 60 s after the handoff still qualify.
    let mut edge = receipt(T1, 1, &clean());
    edge.sample = Some((Uuid::from_u128(1), 2 * SECOND));
    assert_eq!(one(edge).unwrap().u_ns, 1_000_000_000);
    let mut aged = receipt(T1, 1, &clean());
    aged.handoff = tick(aged.receive.after_ns - 60 * SECOND);
    one(aged).unwrap();

    type Case = (&'static str, fn(&mut ReadReceipt));
    let cases: [Case; 10] = [
        ("no sample", |r| r.sample = None),
        ("u above 1 s", |r| r.sample = Some((Uuid::from_u128(1), 2 * SECOND + 1))),
        ("a negative u2", |r| r.sample = Some((Uuid::from_u128(1), -1))),
        ("send of another epoch", |r| r.send.epoch = OTHER),
        ("receipt of another epoch", |r| r.receive.epoch = OTHER),
        ("receipt in another domain", |r| {
            r.receive.domain = ClockDomain::new(Uuid::from_u128(9), -1, 7).unwrap();
        }),
        ("EOF over 60 s after the handoff", |r| {
            r.handoff = tick(r.receive.after_ns - 60 * SECOND - 1);
        }),
        ("a handoff after EOF", |r| r.handoff = tick(r.receive.after_ns + 1)),
        ("a wall step between send and receipt", |r| r.receive.wall_seconds += 1),
        ("a receipt before its send", |r| {
            r.receive = capture(T1 - TRIP);
            r.handoff = tick(T1 - 2 * TRIP);
        }),
    ];
    for (case, mutate) in cases {
        let mut broken = receipt(T1, 1, &clean());
        mutate(&mut broken);
        let refused = refusal(broken);
        assert_eq!(refused, ObservationRefusal::Clock, "{case}");
        assert_eq!(refused.abandon_reason(), "clock_invalid");
    }
    // The epoch is this process's, not the receipt's.
    let operated = operated();
    let elsewhere = Expected { epoch: OTHER, ..expected(&operated) };
    let refused = observation(receipt(T1, 1, &clean()), &elsewhere).unwrap_err();
    assert_eq!(refused, ObservationRefusal::Clock);
}

#[test]
fn observations_must_be_five_seconds_apart() {
    spaced(5 * SECOND).unwrap();
    for gap in [5 * SECOND - 1, 0, -2 * TRIP] {
        let refused = spaced(gap).unwrap_err();
        assert_eq!(refused, ObservationRefusal::Spacing, "{gap} ns");
        assert_eq!(refused.abandon_reason(), "clock_invalid");
    }
    // Ticks of another domain are not comparable.
    let mut elsewhere = receipt(o2_start(6 * SECOND), 2, &clean());
    let other = ClockDomain::new(Uuid::from_u128(9), -1, 7).unwrap();
    (elsewhere.send.domain, elsewhere.receive.domain) = (other, other);
    elsewhere.handoff = TickCapture::new(other, 106, 0).unwrap();
    let refused = both(receipt(T1, 1, &clean()), elsewhere).unwrap_err();
    assert_eq!(refused, ObservationRefusal::Spacing);
}

#[test]
fn a_wall_step_or_a_shared_sample_between_observations_refuses() {
    // O2 internally coherent, but its wall stepped 2 s against its ticks.
    let mut stepped = receipt(o2_start(5 * SECOND), 2, &clean());
    stepped.send.wall_seconds += 2;
    stepped.receive.wall_seconds += 2;
    let refused = both(receipt(T1, 1, &clean()), stepped).unwrap_err();
    assert_eq!(refused, ObservationRefusal::Clock);
    // Each observation is on its own on-demand sample.
    let shared = both(receipt(T1, 1, &clean()), receipt(o2_start(5 * SECOND), 1, &clean()));
    assert_eq!(shared.unwrap_err(), ObservationRefusal::Clock);
}

#[test]
fn observations_disagreeing_by_more_than_a_cent_refuse() {
    // Each within 0.01 of the run's 1805.12, 0.011 apart.
    let first = receipt(T1, 1, &with_quote(dec!(1805.126), Decimal::ZERO));
    let second = receipt(o2_start(5 * SECOND), 2, &with_quote(dec!(1805.115), Decimal::ZERO));
    let refused = both(first, second).unwrap_err();
    assert_eq!(refused, ObservationRefusal::Disagree);
    assert_eq!(refused.abandon_reason(), "observations_disagree");
    // Exactly 0.01 apart agrees.
    let first = receipt(T1, 1, &with_quote(dec!(1805.125), Decimal::ZERO));
    let second = receipt(o2_start(5 * SECOND), 2, &with_quote(dec!(1805.115), Decimal::ZERO));
    both(first, second).unwrap();
}

#[test]
fn every_refusal_abandons_with_a_reason_of_migration_55() {
    use ObservationRefusal as R;
    // venue_cutovers_abandon_reason (migration 55).
    let closed = [
        "check_failed",
        "report_changed",
        "generation_changed",
        "observation_failed",
        "observations_disagree",
        "clock_invalid",
        "discrepancy_open",
        "month_changed",
        "version_mismatch",
        "timeout",
        "operator",
    ];
    let all = [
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
    ];
    for refusal in all {
        assert!(closed.contains(&refusal.abandon_reason()), "{refusal:?}");
    }
}

/// The venue side as a script: each `account` takes the next answer and
/// records when it was asked; `still_holds` records the sample it judged.
struct Script {
    answers: Mutex<VecDeque<Result<ReadReceipt, TimeError>>>,
    asked: Mutex<Vec<Instant>>,
    judged: Mutex<Vec<Uuid>>,
    holds: bool,
}

impl Script {
    fn new(answers: Vec<Result<ReadReceipt, TimeError>>, holds: bool) -> Self {
        Self {
            answers: Mutex::new(answers.into()),
            asked: Mutex::new(Vec::new()),
            judged: Mutex::new(Vec::new()),
            holds,
        }
    }

    fn asked(&self) -> Vec<Instant> {
        self.asked.lock().unwrap().clone()
    }
}

impl ObservationVenue for Script {
    async fn account(&self, _deadline: Instant) -> Result<ReadReceipt, TimeError> {
        self.asked.lock().unwrap().push(Instant::now());
        let next = self.answers.lock().unwrap().pop_front();
        next.unwrap_or(Err(TimeError::Venue))
    }

    fn still_holds(&self, receipt: &ReadReceipt) -> Result<(), TimeError> {
        self.judged.lock().unwrap().extend(receipt.sample.map(|(id, _)| id));
        if self.holds {
            Ok(())
        } else {
            Err(TimeError::Native)
        }
    }
}

fn agreeing() -> Vec<Result<ReadReceipt, TimeError>> {
    vec![
        Ok(receipt(T1, 1, &clean())),
        Ok(receipt(o2_start(5 * SECOND), 2, &clean())),
    ]
}

#[tokio::test(start_paused = true)]
async fn o2_is_read_five_seconds_after_o1_and_judged_again() {
    let operated = operated();
    let venue = Script::new(agreeing(), true);
    let observations = observe_both(&venue, &expected(&operated)).await.unwrap();
    assert_eq!(observations.o2.sample_id, Uuid::from_u128(2));
    let asked = venue.asked();
    assert_eq!(asked.len(), 2, "one ACCOUNT read each");
    assert!(asked[1] - asked[0] >= Duration::from_secs(5));
    // Only O2 is judged again: O2's sample replaced O1's.
    assert_eq!(*venue.judged.lock().unwrap(), vec![Uuid::from_u128(2)]);
}

#[tokio::test(start_paused = true)]
async fn a_stale_o2_or_a_refused_o1_ends_the_observations() {
    let operated = operated();
    let expected = expected(&operated);
    let stale = Script::new(agreeing(), false);
    let refused = observe_both(&stale, &expected).await.unwrap_err();
    assert_eq!(refused, ObservationRefusal::Stale);
    assert_eq!(refused.abandon_reason(), "clock_invalid");
    // A failed or refused O1 sends no O2.
    let failed = Script::new(vec![Err(TimeError::Busy)], true);
    assert_eq!(observe_both(&failed, &expected).await.unwrap_err(), ObservationRefusal::Read);
    assert_eq!(failed.asked().len(), 1);
    let mut foreign = account(&clean());
    foreign.uid = UID + 1;
    let mut first = receipt(T1, 1, &clean());
    first.body = ReadBody::Closed(SpotReadBody::Account(foreign));
    let foreign = Script::new(vec![Ok(first)], true);
    assert_eq!(observe_both(&foreign, &expected).await.unwrap_err(), ObservationRefusal::Uid);
    assert_eq!(foreign.asked().len(), 1);
    // A failed O2 refuses as a read.
    let lost = Script::new(vec![Ok(receipt(T1, 1, &clean())), Err(TimeError::Expired)], true);
    assert_eq!(observe_both(&lost, &expected).await.unwrap_err(), ObservationRefusal::Read);
    assert!(lost.judged.lock().unwrap().is_empty());
}

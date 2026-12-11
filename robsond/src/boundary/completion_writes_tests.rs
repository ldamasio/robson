//! 8p-5 completion-write proofs (8p PLAN-r3 §6.5 step 9). Pure: every input
//! is qualified before a statement: the mark, the snapshot as the calculus of
//! its inputs, the revision against its reopening, the completion clock, the
//! digest and each leg's evidence against its proof branch. PostgreSQL 16: a
//! zero activation basis completes revision 1 at a positive `E(B)`; a
//! duplicate or a stale revision refuses and its transaction rolls back; a
//! reopened month's effective basis is the minimum of its revisions, never
//! above it; two carried legs land as one multi-row insert with the
//! calculus's values, and a leg without its ledger row refuses the count.
//! Fixture rows are written directly: their writers are 8m's, 8l-3's, 8p-2's
//! and 8p-7's.
use anyhow::{ensure, Result};
use chrono::TimeZone as _;
use robson_eventlog::certificate::participate;
use robson_exec::{
    boundary_carry::{Boundary, Fill, LegOrder, LegTerms},
    venue::{AccountKind, OrderPhase, VenueId},
};
use rust_decimal_macros::dec;
use serde_json::json;
use sqlx::{postgres::PgRow, PgPool, Row as _};

use super::{
    super::context::{read_context, Activation, Mark},
    *,
};
use crate::{
    balance_accounting::{GenerationCell, BOUNDS},
    venue_ledger_store::{
        cash::{CashState, ExpectedQuote},
        settlement::{CommissionAssets, SettlementBarrier, UnsettledLegs},
    },
};

const SPOT: &str = VenueId::BINANCE_SPOT;
const SYMBOL: &str = "BTCUSDT"; // A labelled fixture pair, never a policy restriction.
const ASSETS: &[CommissionAssets<'static>] = &[CommissionAssets {
    symbol: SYMBOL,
    base: "BTC",
    quote: "USDT",
}];

fn utc(text: &str) -> DateTime<Utc> {
    text.parse().expect("RFC 3339 fixture time")
}

fn january() -> NaiveDate {
    NaiveDate::from_ymd_opt(2027, 1, 1).unwrap()
}

fn december() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 1).unwrap()
}

fn b() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).single().unwrap()
}

/// The cutover anchor's (and the certified activation's) `as_of`.
fn cut() -> DateTime<Utc> {
    utc("2026-12-15T12:00:00Z")
}

fn valid(at: DateTime<Utc>) -> RobsonTime {
    RobsonTime { at, verdict: Some(ClockVerdict::Valid) }
}

fn minutes(n: i64) -> DateTime<Utc> {
    b() + TimeDelta::minutes(n)
}

fn id(n: u64) -> VenueIntId {
    n.to_string().parse().unwrap()
}

// ---- legs, as 8p-4 reads them ----

fn terms() -> LegTerms {
    LegTerms {
        gap_bps: dec!(10),
        taker_bps: dec!(10),
        remainder_reserve: dec!(0.1),
        admission_charge: dec!(1),
    }
}

fn order(exchange: u64, kind: LegOrderKind, status: &str, live: DateTime<Utc>) -> LegOrder {
    LegOrder {
        exchange_order_id: id(exchange),
        kind,
        status: status.into(),
        phase: OrderPhase::from_binance_spot_status(status),
        orig_qty: dec!(1),
        stop_price: None,
        live_seen: valid(live),
        terminal_seen: None,
        first_attempt: Some(valid(live - TimeDelta::seconds(1))),
        fills: Vec::new(),
        lookup: None,
        venue_record_times: Default::default(),
    }
}

fn leg(
    position_id: PositionId,
    executable: Option<Decimal>,
    orders: Vec<LegOrder>,
) -> CandidateLeg {
    CandidateLeg {
        position_id,
        cohort_month: Some(december()),
        executable,
        terms: terms(),
        orders,
        summarized_sold_before_b: Decimal::ZERO,
        cancels: Vec::new(),
        dust: None,
    }
}

/// December's entry still on the book at B: in flight, G_B 0, floor −a.
fn in_flight(position_id: PositionId) -> CandidateLeg {
    let entry = order(8_100_001, LegOrderKind::Entry, "NEW", b() - TimeDelta::hours(1));
    leg(position_id, None, vec![entry])
}

/// December's filled entry of 1 and its stop at 90, acknowledged an hour
/// before B and trading 0.4 ten minutes after it: protected by (b2).
fn stopped(position_id: PositionId) -> CandidateLeg {
    let (filled, acknowledged) = (b() - TimeDelta::hours(2), b() - TimeDelta::hours(3));
    let mut entry = order(8_100_002, LegOrderKind::Entry, "FILLED", acknowledged);
    entry.terminal_seen = Some(valid(filled + TimeDelta::seconds(5)));
    entry.fills = vec![Fill {
        trade_time: filled,
        qty: dec!(1),
        price: dec!(100),
        commission: Decimal::ZERO,
    }];
    let live = b() - TimeDelta::hours(1);
    let mut stop = order(8_100_003, LegOrderKind::Stop, "PARTIALLY_FILLED", live);
    stop.stop_price = Some(dec!(90));
    stop.fills = vec![Fill {
        trade_time: minutes(10),
        qty: dec!(0.4),
        price: dec!(90),
        commission: dec!(0.036),
    }];
    leg(position_id, Some(dec!(1)), vec![entry, stop])
}

fn bare(position_id: PositionId) -> LegEvidence {
    LegEvidence {
        position_id,
        vwap: None,
        lookup_sample_id: None,
        stop_trade_id: None,
        cancel: None,
        exclusions: json!([]),
    }
}

fn traded(position_id: PositionId) -> LegEvidence {
    LegEvidence {
        vwap: Some(dec!(100)),
        stop_trade_id: Some(id(8_200_009)),
        ..bare(position_id)
    }
}

fn evidence(at: DateTime<Utc>, sample: Uuid, version: i64) -> RevisionEvidence {
    RevisionEvidence {
        evidence_hash: [0xab; 32],
        digest: Digest { fills: 3, flows: 1, legs: 2 },
        completed_version: version,
        computed_at: at,
        computed_clock: ClockEvidence {
            sample_id: sample,
            wall_delta_ms: 4,
            mono_delta_ms: 5,
            verdict: ClockVerdict::Valid,
        },
    }
}

/// A qualified context as 8p-5's read returns it, on `anchor`.
fn context(
    anchor: (Uuid, DateTime<Utc>),
    revision: i32,
    reopen_seq: Option<i32>,
    mark: Mark,
) -> BoundaryContext {
    BoundaryContext {
        month: january(),
        b: b(),
        revision,
        reopen_seq,
        activation: Activation {
            cutover_id: Uuid::from_u128(0xc0),
            month: december(),
            as_of: cut(),
            basis: Decimal::ZERO,
            anchor_id: anchor.0,
        },
        anchor,
        quote_b: dec!(1805),
        mark,
        barrier: SettlementBarrier {
            unsettled: UnsettledLegs::default(),
            life_meets_month: false,
            invalidations: 0,
            not_begun: false,
        },
        cash: CashState {
            expected: ExpectedQuote {
                anchor: Some(anchor),
                impaired: false,
                value: Some(dec!(1805)),
            },
            impaired_now: false,
            defined_now: true,
            expected_now: Some(dec!(1805)),
            open_missing: false,
            missing_before_t: false,
            withdrawal_fence: false,
            effective_minimum: None,
        },
    }
}

fn fetch() -> Mark {
    Mark::Fetch { month: january(), now: valid(minutes(5)) }
}

// ---- pure ----

const A: Uuid = Uuid::from_u128(0x1a);
const B: Uuid = Uuid::from_u128(0x1b);

struct Case {
    context: BoundaryContext,
    mark: Decimal,
    candidates: Vec<CandidateLeg>,
    snapshot: Snapshot,
    legs: Vec<LegEvidence>,
    evidence: RevisionEvidence,
}

impl Case {
    fn good() -> Self {
        let candidates = vec![in_flight(A), stopped(B)];
        let k = Boundary::new(january(), dec!(95)).unwrap();
        Self {
            context: context((Uuid::from_u128(0xa0), cut()), 1, None, fetch()),
            mark: dec!(95),
            snapshot: snapshot(dec!(1805), &candidates, &k).unwrap(),
            candidates,
            legs: vec![bare(A), traded(B)],
            evidence: evidence(minutes(5), Uuid::from_u128(0x5a), 7),
        }
    }

    fn prepare(&self) -> Result<Prepared, Refusal> {
        prepare(&Completion {
            context: &self.context,
            mark: self.mark,
            candidates: &self.candidates,
            snapshot: &self.snapshot,
            legs: &self.legs,
            evidence: &self.evidence,
        })
    }
}

#[test]
fn a_good_completion_maps_the_calculus_and_its_evidence() {
    let case = Case::good();
    let prepared = case.prepare().unwrap();
    assert_eq!((prepared.reason, prepared.carried_count), ("initial", 2));
    assert_eq!(prepared.evidence_hash, "ab".repeat(32));
    assert_eq!(prepared.digest, (3, 1, 2));
    let [flight, inventory] = prepared.rows.as_slice() else {
        panic!("{:?}", prepared.rows);
    };
    assert_eq!((flight.kind, flight.g_b), ("entry_in_flight", dec!(0)));
    assert_eq!((flight.floor_quote, flight.downside), (dec!(-1), dec!(1)));
    assert_eq!((flight.stop.clone(), flight.cohort_month), (None, december()));
    let carried = &case.snapshot.0[1];
    let floor = &carried.protection.as_ref().unwrap().floor;
    let stop = inventory.stop.as_ref().unwrap();
    assert_eq!((inventory.kind, inventory.g_b), ("inventory", dec!(1)));
    assert_eq!(inventory.vwap, Some(dec!(100)));
    assert_eq!((stop.open_after_b, stop.trade), ("trade_after_b", Some(id(8_200_009))));
    assert_eq!((stop.order, stop.trigger), (id(8_100_003), dec!(90)));
    assert_eq!((stop.lookup.clone(), stop.cancel), (None, None));
    assert_eq!(stop.live_seen_at, b() - TimeDelta::hours(1));
    assert_eq!((stop.adverse_fill, stop.floor_price), (floor.adverse_fill, floor.price));
    assert_eq!(inventory.floor_quote, carried.floor);
    assert!(inventory.floor_quote > Decimal::ZERO);
    assert_eq!((inventory.mark_value, inventory.downside), (dec!(95), carried.downside));
    let terms = (inventory.gap_bps, inventory.fee_bps, inventory.reserve_qty);
    assert_eq!(terms, (dec!(10), dec!(10), dec!(0.1)));
    assert_eq!(inventory.exclusions, "[]");
}

#[test]
fn a_mark_or_snapshot_not_of_the_inputs_refuses() {
    let stored = Case {
        context: context((Uuid::from_u128(0xa0), cut()), 2, Some(1), Mark::Stored(dec!(96))),
        ..Case::good()
    };
    assert!(matches!(stored.prepare(), Err(Refusal::Mark)));
    assert!(matches!(Case { mark: dec!(0), ..Case::good() }.prepare(), Err(Refusal::Mark)));
    let mut raised = Case::good();
    raised.snapshot.1.basis += dec!(1);
    assert!(matches!(raised.prepare(), Err(Refusal::Snapshot)));
    let mut dropped = Case::good();
    dropped.candidates.pop();
    assert!(matches!(dropped.prepare(), Err(Refusal::Snapshot)));
    // Another quote_B than the snapshot's.
    let mut quoted = Case::good();
    quoted.context.quote_b = dec!(1806);
    assert!(matches!(quoted.prepare(), Err(Refusal::Snapshot)));
}

#[test]
fn the_revision_clock_and_digest_are_qualified() {
    for (revision, seq) in [(1, Some(1)), (2, None), (0, None), (2, Some(0))] {
        let case = Case {
            context: context((Uuid::from_u128(0xa0), cut()), revision, seq, fetch()),
            ..Case::good()
        };
        assert!(matches!(case.prepare(), Err(Refusal::Revision)), "{revision} {seq:?}");
    }
    let reopened = Case {
        context: context((Uuid::from_u128(0xa0), cut()), 2, Some(1), Mark::Stored(dec!(95))),
        ..Case::good()
    };
    assert_eq!(reopened.prepare().unwrap().reason, "reopened");
    let mut early = Case::good();
    early.evidence.computed_at = b() + TimeDelta::seconds(59);
    assert!(matches!(early.prepare(), Err(Refusal::Clock)));
    let mut invalid = Case::good();
    invalid.evidence.computed_clock.verdict = ClockVerdict::Invalid;
    assert!(matches!(invalid.prepare(), Err(Refusal::Clock)));
    let mut huge = Case::good();
    huge.evidence.digest.legs = u64::MAX;
    assert!(matches!(huge.prepare(), Err(Refusal::Digest)));
}

#[test]
fn leg_evidence_must_be_exactly_its_proofs() {
    let refused = |legs: Vec<LegEvidence>| Case { legs, ..Case::good() }.prepare();
    let missing = refused(vec![bare(A)]);
    assert!(matches!(missing, Err(Refusal::Legs { carried: 2, evidence: 1 })), "{missing:?}");
    let swapped = refused(vec![traded(B), bare(A)]);
    assert!(matches!(swapped, Err(Refusal::Evidence(A))), "{swapped:?}");
    // (b2) needs its trade id and admits no other branch's id.
    assert!(matches!(refused(vec![bare(A), bare(B)]), Err(Refusal::Evidence(B))));
    let cancel = Some((Uuid::from_u128(0xca), valid(minutes(1))));
    let both = LegEvidence { cancel, ..traded(B) };
    assert!(matches!(refused(vec![bare(A), both]), Err(Refusal::Evidence(B))));
    let looked = LegEvidence {
        lookup_sample_id: Some(Uuid::from_u128(0x5b)),
        ..traded(B)
    };
    assert!(matches!(refused(vec![bare(A), looked]), Err(Refusal::Evidence(B))));
    // An unprotected leg takes no proof id.
    let unproven = LegEvidence { stop_trade_id: Some(id(1)), ..bare(A) };
    assert!(matches!(refused(vec![unproven, traded(B)]), Err(Refusal::Evidence(A))));
    // Exclusions are a JSON array of at most 64 entries.
    for exclusions in [json!({}), json!(null), json!(vec![0; 65])] {
        let wrong = LegEvidence { exclusions, ..bare(A) };
        assert!(matches!(refused(vec![wrong, traded(B)]), Err(Refusal::Evidence(A))));
    }
    let full = LegEvidence {
        exclusions: json!(vec![0; 64]),
        ..bare(A)
    };
    assert!(refused(vec![full, traded(B)]).is_ok());
}

/// A (b3) proof stores Robson's own cancel only: the attempt must be one of
/// the leg's successful `cancelled` cancels of the stop, at B + 2 s or later.
#[test]
fn a_cancel_proof_stores_only_its_own_cancel() {
    let attempt = valid(minutes(1));
    let mut candidates = vec![stopped(B)];
    let stop = &mut candidates[0].orders[1];
    (stop.status, stop.phase) = ("CANCELED".into(), OrderPhase::Terminal);
    stop.fills.clear();
    stop.terminal_seen = Some(valid(minutes(1) + TimeDelta::seconds(1)));
    candidates[0].cancels = vec![robson_exec::boundary_carry::CancelIntent {
        position_id: B,
        cancels_order_id: id(8_100_003),
        venue_outcome: Some("success".into()),
        cancel_class: Some("cancelled".into()),
        first_attempt: Some(attempt),
    }];
    let k = Boundary::new(january(), dec!(95)).unwrap();
    let computed = snapshot(dec!(1805), &candidates, &k).unwrap();
    let open = computed.0[0].protection.as_ref().map(|p| p.open_after_b);
    assert_eq!(open, Some(OpenAfterB::RobsonCancelAfterB));
    let case = |cancel| Case {
        candidates: candidates.clone(),
        snapshot: computed.clone(),
        legs: vec![LegEvidence { cancel, ..bare(B) }],
        ..Case::good()
    };
    let intent = Uuid::from_u128(0xca);
    let prepared = case(Some((intent, attempt))).prepare().unwrap();
    let stop = prepared.rows[0].stop.clone().unwrap();
    assert_eq!(stop.open_after_b, "robson_cancel_after_b");
    assert_eq!(stop.cancel, Some((intent, minutes(1))));
    let other = valid(minutes(2));
    for cancel in [None, Some((intent, other))] {
        assert!(matches!(case(cancel).prepare(), Err(Refusal::Evidence(B))), "{cancel:?}");
    }
}

// ---- PostgreSQL 16 ----

/// A tenant's balance venue with a certified activation of December 2026 at
/// basis 0, its observed cutover anchor of quote 1805 at [`cut`], and
/// January's pending snapshot.
struct Rig {
    accounting: BalanceAccounting,
    tenant: Uuid,
    sample: Uuid,
    epoch: Uuid,
    anchor: Uuid,
}

/// January's snapshot (state, revision, effective basis), its revision count
/// and the venue's version.
type State = (String, i32, Option<Decimal>, i64, i64);

/// A revision's basis, `quote_b`, reason, reopening and completed version.
type Stored = (Decimal, Decimal, String, Option<i32>, i64);

impl Rig {
    async fn new(pool: &PgPool) -> Result<Self> {
        let (tenant, epoch, sample) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        sqlx::query(
            "INSERT INTO accounting_state (tenant_id,venue_id,budget_model) VALUES ($1,$2,'net_from_start_non_expanding_v1')",
        )
        .bind(tenant)
        .bind(SPOT)
        .execute(pool)
        .await?;
        sqlx::query("INSERT INTO process_epochs (epoch_id,tenant_id,binary_version) VALUES ($1,$2,'8p-5-fixture')")
            .bind(epoch).bind(tenant).execute(pool).await?;
        sqlx::query("INSERT INTO clock_samples (sample_id,tenant_id,venue_id,process_epoch,clock_domain,send_wall_seconds,send_wall_nanoseconds,send_tick_before,send_tick_after,receive_wall_seconds,receive_wall_nanoseconds,receive_tick_before,receive_tick_after,server_ms,theta2_ns,r_low_ns,r_high_ns,u2_ns,numeric_verdict,numeric_failures,algorithm_version,recorded_at) VALUES ($1,$2,'binance:spot',$3,ROW('boottime',$4::uuid,0,0)::budget_clock_domain_v38,1794614400,0,0,0,1794614400,0,0,0,0,-3589228800000000000,0,0,3589228800200000000,'invalid',1,1,now())")
            .bind(sample).bind(tenant).bind(epoch).bind(Uuid::now_v7())
            .execute(pool).await?;
        let accounting = BalanceAccounting::for_daemon(
            AccountKind::BalanceAccount,
            tenant,
            &VenueId::new(SPOT),
            &GenerationCell::default(),
        )
        .expect("a balance account");
        let mut rig = Self {
            accounting,
            tenant,
            sample,
            epoch,
            anchor: Uuid::now_v7(),
        };
        let cutover = Uuid::now_v7();
        sqlx::query(include_str!("../../tests/fixtures/cutover_run.sql"))
            .bind(SPOT)
            .bind(tenant)
            .bind(cutover)
            .execute(pool)
            .await?;
        rig.anchor = rig.observed(pool, "cutover", Some(cutover), cut(), dec!(1805)).await?;
        sqlx::query(
            "INSERT INTO activation_bases (tenant_id, venue_id, cutover_id, month, previous_basis, \
             quote_total, basis, state, created_at) \
             VALUES ($1, $2, $3, '2026-12-01', 0, 1805, 0, 'pending', $4 - INTERVAL '1 hour')",
        )
        .bind(tenant).bind(SPOT).bind(cutover).bind(cut())
        .execute(pool).await?;
        sqlx::query(
            "UPDATE activation_bases SET state = 'certified', certified_at = $2, as_of = $2 \
             WHERE cutover_id = $1",
        )
        .bind(cutover)
        .bind(cut())
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO boundary_snapshots (tenant_id, venue_id, month, as_of, state, revision, \
             reopen_count, pending_since) VALUES ($1, $2, $3, $4, 'pending', 0, 0, $4)",
        )
        .bind(tenant)
        .bind(SPOT)
        .bind(january())
        .bind(b())
        .execute(pool)
        .await?;
        Ok(rig)
    }

    /// An observed anchor at `as_of` on the hull [as_of − 10 s, as_of + 500
    /// ms].
    async fn observed(
        &self,
        pool: &PgPool,
        kind: &str,
        cutover: Option<Uuid>,
        as_of: DateTime<Utc>,
        quote: Decimal,
    ) -> Result<Uuid> {
        let id = Uuid::now_v7();
        sqlx::query("INSERT INTO cash_anchors (anchor_id,tenant_id,venue_id,kind,cutover_id,quote,as_of,send_at,receive_at,u_ns,sample_id,epoch_id,interval_start,interval_end,depends_start,depends_end)
            VALUES ($1,$2,'binance:spot',$3,$4,$5,$6,$6+interval '150 ms',$6+interval '350 ms',150000000,$7,$8,$6,$6+interval '500 ms',$6-interval '10 s',$6+interval '500 ms')")
            .bind(id).bind(self.tenant).bind(kind).bind(cutover).bind(quote).bind(as_of).bind(self.sample).bind(self.epoch)
            .execute(pool).await?;
        Ok(id)
    }

    /// A December balance leg's ledger rows (route, admission, leg).
    async fn ledger_leg(&self, pool: &PgPool, leg: Uuid) -> Result<()> {
        let (admission, scope) = (Uuid::now_v7(), format!("cw-{}", self.tenant));
        let created = utc("2026-12-20T00:00:00Z");
        sqlx::query("INSERT INTO leg_routes VALUES ($1,$2,'binance:spot',$3,$4)")
            .bind(leg)
            .bind(self.tenant)
            .bind(&scope)
            .bind(created)
            .execute(pool)
            .await?;
        sqlx::query("INSERT INTO balance_leg_admissions (entry_intent_id,position_id,tenant_id,venue_id,account_scope,symbol,decided_month,taker_bps,gap_bps,notional_margin_bps,min_notional,lot_step,fee_asset_policy,envelope_source,envelope_as_of,envelope_hash,planned_qty,requested_qty,reference_price,remainder_reserve,admission_charge,initial_trigger,created_at)
            VALUES ($1,$2,$3,'binance:spot',$4,$5,'2026-12-01',10,10,2,5,0.00001,'base','fixture rules',$6,'fixture-hash',1,1,100,0.1,1,90,$6)")
            .bind(admission).bind(leg).bind(self.tenant).bind(&scope).bind(SYMBOL).bind(created)
            .execute(pool).await?;
        sqlx::query("INSERT INTO balance_legs (position_id,tenant_id,venue_id,account_scope,symbol,admission_intent_id,decided_month,target_trigger,gross_qty,acquisition_cost,base_commission,base_commission_final,executable_qty,consumed_cum,created_at)
            VALUES ($1,$2,'binance:spot',$3,$4,$5,'2026-12-01',90,1,100,0.001,false,0.9,0,$6)")
            .bind(leg).bind(self.tenant).bind(&scope).bind(SYMBOL).bind(admission).bind(created)
            .execute(pool).await?;
        Ok(())
    }

    /// 8p-7's durable reopening `seq` of revision `from`, written directly.
    async fn reopen(&self, pool: &PgPool, seq: i32, from: i32) -> Result<()> {
        sqlx::query("INSERT INTO boundary_reopenings (tenant_id,venue_id,month,reopen_seq,from_revision,detected_at,cause,revision_d_fills,revision_d_flows,revision_d_legs,observed_d_fills,observed_d_flows,observed_d_legs,evidence_ids)
            VALUES ($1,'binance:spot',$2,$3,$4,$5,'impaired',0,0,0,0,0,0,'[]')")
            .bind(self.tenant).bind(january()).bind(seq).bind(from).bind(minutes(6))
            .execute(pool).await?;
        sqlx::query("UPDATE boundary_snapshots SET state = 'reopened', reopen_count = $2 WHERE tenant_id = $1")
            .bind(self.tenant)
            .bind(seq)
            .execute(pool)
            .await?;
        Ok(())
    }

    /// One completion transaction as 8p-5's composes it: `BEGIN`, the
    /// bounds, the key, the bump, the context (read here, or `given`), the
    /// writes; `COMMIT` on `Ok` only, otherwise `ROLLBACK`.
    async fn complete(
        &self,
        pool: &PgPool,
        at: DateTime<Utc>,
        mark: Decimal,
        given: Option<&BoundaryContext>,
        tamper: impl FnOnce(&mut BoundaryContext),
    ) -> Result<(BoundaryContext, Result<Written, Refusal>)> {
        let mut tx = pool.begin().await?;
        sqlx::query(BOUNDS).execute(&mut *tx).await?;
        let key = participate(&mut tx).await?;
        let version = self.accounting.advance_participating(&mut tx, &key).await?;
        let mut context = match given {
            Some(context) => context.clone(),
            None => {
                read_context(&mut tx, &key, &self.accounting, january(), valid(at), ASSETS).await?
            },
        };
        tamper(&mut context);
        let k = context.boundary(mark).expect("the context's mark");
        let computed = snapshot(context.quote_b, &[], &k).expect("no leg");
        let evidence = evidence(at, self.sample, version.expect("the venue's row"));
        let completion = Completion {
            context: &context,
            mark,
            candidates: &[],
            snapshot: &computed,
            legs: &[],
            evidence: &evidence,
        };
        let written = write_snapshot_completion(&mut tx, &key, &self.accounting, &completion).await;
        match written {
            Ok(_) => tx.commit().await?,
            Err(_) => tx.rollback().await?,
        }
        Ok((context, written))
    }

    async fn state(&self, pool: &PgPool) -> Result<State> {
        Ok(sqlx::query_as(
            "SELECT s.state, s.revision, s.effective_basis, \
             (SELECT count(*) FROM boundary_snapshot_revisions r WHERE r.tenant_id = $1), a.version \
             FROM boundary_snapshots s JOIN accounting_state a USING (tenant_id, venue_id) \
             WHERE s.tenant_id = $1",
        )
        .bind(self.tenant)
        .fetch_one(pool)
        .await?)
    }

    /// Revision `n`'s basis, `quote_b`, reason, reopening and version.
    async fn revision(&self, pool: &PgPool, n: i32) -> Result<Stored> {
        Ok(sqlx::query_as(
            "SELECT basis, quote_b, reason, reopen_seq, completed_version \
             FROM boundary_snapshot_revisions WHERE tenant_id = $1 AND revision = $2",
        )
        .bind(self.tenant)
        .bind(n)
        .fetch_one(pool)
        .await?)
    }
}

fn code(refusal: &Refusal) -> Option<String> {
    match refusal {
        Refusal::Database(error) => {
            error.as_database_error().and_then(|d| d.code()).map(|c| c.to_string())
        },
        _ => None,
    }
}

/// ZB test 4 through the writes: a zero activation basis, no leg and no
/// flow complete revision 1 at quote_B = E(B) = 1805, positive; the snapshot
/// is complete at effective 1805; the revision stores the mark's kline, the
/// hash, the digest, the bumped version and the clock.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn zero_basis_activation_completes_at_a_positive_quote_b(pool: PgPool) -> Result<()> {
    let rig = Rig::new(&pool).await?;
    let (.., before) = rig.state(&pool).await?;
    let (_, written) = rig.complete(&pool, minutes(5), dec!(97000.5), None, |_| {}).await?;
    let written = written?;
    let expected = Written {
        revision: 1,
        effective_basis: dec!(1805),
        carried: 0,
    };
    ensure!(written == expected, "{written:?}");
    let state = rig.state(&pool).await?;
    ensure!(state == ("complete".into(), 1, Some(dec!(1805)), 1, before + 1), "{state:?}");
    let revision = rig.revision(&pool, 1).await?;
    let initial = (dec!(1805), dec!(1805), "initial".into(), None, before + 1);
    ensure!(revision == initial, "{revision:?}");
    let mark: (Decimal, DateTime<Utc>, DateTime<Utc>, String, i64, i64, i64) = sqlx::query_as(
        "SELECT mark_price, mark_kline_open_time, mark_kline_close_time, evidence_hash, d_fills, \
         d_flows, d_legs FROM boundary_snapshot_revisions WHERE tenant_id = $1",
    )
    .bind(rig.tenant)
    .fetch_one(&pool)
    .await?;
    let kline = (b() - TimeDelta::seconds(60), b() - TimeDelta::milliseconds(1));
    ensure!(mark == (dec!(97000.5), kline.0, kline.1, "ab".repeat(32), 3, 1, 2), "{mark:?}");
    let computed: (i32, Uuid, i64, i64, String, DateTime<Utc>, DateTime<Utc>) = sqlx::query_as(
        "SELECT r.carried_count, r.anchor_id, r.computed_clock_wall_delta_ms, \
         r.computed_clock_mono_delta_ms, r.budget_model, r.computed_at, s.completed_at \
         FROM boundary_snapshot_revisions r JOIN boundary_snapshots s USING (tenant_id, venue_id, month) \
         WHERE r.tenant_id = $1",
    )
    .bind(rig.tenant)
    .fetch_one(&pool)
    .await?;
    let model = "net_from_start_non_expanding_v1".to_string();
    ensure!(computed == (0, rig.anchor, 4, 5, model, minutes(5), minutes(5)), "{computed:?}");
    Ok(())
}

/// A second write of revision 1 (a stale context after its commit) fails on
/// the revision's key and rolls back with its bump; a context claiming a
/// revision the row is not one short of writes its revision, finds no row to
/// complete, refuses, and rolls that revision back.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn duplicate_or_stale_revision_rolls_back(pool: PgPool) -> Result<()> {
    let rig = Rig::new(&pool).await?;
    let (first, written) = rig.complete(&pool, minutes(5), dec!(97000.5), None, |_| {}).await?;
    written?;
    let complete = rig.state(&pool).await?;
    let (_, again) = rig.complete(&pool, minutes(6), dec!(97000.5), Some(&first), |_| {}).await?;
    let refused = again.expect_err("revision 1 exists");
    ensure!(code(&refused).as_deref() == Some("23505"), "{refused:?}");
    ensure!(rig.state(&pool).await? == complete, "the duplicate moved nothing, nor its bump");

    rig.reopen(&pool, 1, 1).await?;
    let reopened = rig.state(&pool).await?;
    let skip = |context: &mut BoundaryContext| context.revision = 3;
    let (_, stale) = rig.complete(&pool, minutes(7), dec!(97000.5), None, skip).await?;
    ensure!(matches!(stale, Err(Refusal::Stale)), "{stale:?}");
    ensure!(rig.state(&pool).await? == reopened, "revision 3 rolled back with its bump");
    let foreign = |context: &mut BoundaryContext| context.reopen_seq = Some(2);
    let (_, wrong) = rig.complete(&pool, minutes(7), dec!(97000.5), None, foreign).await?;
    ensure!(wrong.is_err(), "a reopening that is not the row's: {wrong:?}");
    ensure!(rig.state(&pool).await? == reopened);
    Ok(())
}

/// Reopened twice: revision 2 at a higher quote_B keeps the effective basis
/// at revision 1's; revision 3 at a lower one lowers it. Each recomputation
/// reuses the stored mark.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn reopened_effective_basis_never_increases(pool: PgPool) -> Result<()> {
    let rig = Rig::new(&pool).await?;
    let (_, first) = rig.complete(&pool, minutes(5), dec!(97000.5), None, |_| {}).await?;
    ensure!(first?.effective_basis == dec!(1805));

    rig.reopen(&pool, 1, 1).await?;
    rig.observed(&pool, "reanchor", None, cut() + TimeDelta::days(3), dec!(1900))
        .await?;
    let (context, second) = rig.complete(&pool, minutes(10), dec!(97000.5), None, |_| {}).await?;
    ensure!(context.mark == Mark::Stored(dec!(97000.5)) && context.quote_b == dec!(1900));
    ensure!(
        second?
            == Written {
                revision: 2,
                effective_basis: dec!(1805),
                carried: 0
            }
    );
    let (basis, quote, reason, seq, _) = rig.revision(&pool, 2).await?;
    ensure!((basis, quote, seq) == (dec!(1900), dec!(1900), Some(1)) && reason == "reopened");
    let (_, revision, effective, ..) = rig.state(&pool).await?;
    ensure!((revision, effective) == (2, Some(dec!(1805))), "{effective:?}");

    rig.reopen(&pool, 2, 2).await?;
    rig.observed(&pool, "reanchor", None, cut() + TimeDelta::days(4), dec!(1700))
        .await?;
    let (_, third) = rig.complete(&pool, minutes(15), dec!(97000.5), None, |_| {}).await?;
    ensure!(
        third?
            == Written {
                revision: 3,
                effective_basis: dec!(1700),
                carried: 0
            }
    );
    let state = rig.state(&pool).await?;
    let lowered = (state.1, state.2, state.3) == (3, Some(dec!(1700)), 3);
    ensure!(state.0 == "complete" && lowered, "{state:?}");
    Ok(())
}

/// Two carried legs, one in flight and one protected by a trade after B,
/// land in one multi-row insert with the calculus's values and their own
/// ledger scope and symbol; the totals and the basis follow. A third leg
/// with no ledger row writes one row short: the count refuses and the whole
/// completion rolls back.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn carried_legs_land_in_one_insert_with_their_values(pool: PgPool) -> Result<()> {
    let rig = Rig::new(&pool).await?;
    let (flight, protected, orphan) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    rig.ledger_leg(&pool, flight).await?;
    rig.ledger_leg(&pool, protected).await?;
    let context = context((rig.anchor, cut()), 1, None, fetch());
    let k = Boundary::new(january(), dec!(95)).unwrap();
    let write = |candidates: Vec<CandidateLeg>, legs: Vec<LegEvidence>| {
        let (pool, rig, context) = (&pool, &rig, &context);
        async move {
            let mut tx = pool.begin().await?;
            sqlx::query(BOUNDS).execute(&mut *tx).await?;
            let key = participate(&mut tx).await?;
            let version = rig.accounting.advance_participating(&mut tx, &key).await?;
            let computed = snapshot(dec!(1805), &candidates, &k).expect("the calculus");
            let evidence = evidence(minutes(5), rig.sample, version.expect("the venue's row"));
            let completion = Completion {
                context,
                mark: dec!(95),
                candidates: &candidates,
                snapshot: &computed,
                legs: &legs,
                evidence: &evidence,
            };
            let written =
                write_snapshot_completion(&mut tx, &key, &rig.accounting, &completion).await;
            match written {
                Ok(_) => tx.commit().await?,
                Err(_) => tx.rollback().await?,
            }
            anyhow::Ok((computed, written))
        }
    };
    let before = rig.state(&pool).await?;
    let (_, short) = write(vec![in_flight(flight), stopped(protected), in_flight(orphan)], vec![
        bare(flight),
        traded(protected),
        bare(orphan),
    ])
    .await?;
    let counted = matches!(
        short,
        Err(Refusal::Rows {
            table: "boundary_carried_legs",
            written: 2,
            expected: 3
        })
    );
    ensure!(counted, "{short:?}");
    ensure!(rig.state(&pool).await? == before, "nothing of it stays");

    let candidates = vec![in_flight(flight), stopped(protected)];
    let (computed, written) = write(candidates, vec![bare(flight), traded(protected)]).await?;
    let (carried, totals) = &computed;
    ensure!(
        written?
            == Written {
                revision: 1,
                effective_basis: totals.basis,
                carried: 2
            }
    );
    ensure!(totals.basis == dec!(1805) + totals.floors && totals.floors > dec!(-1));
    let rows = sqlx::query(
        "SELECT * FROM boundary_carried_legs WHERE tenant_id = $1 AND revision = 1 ORDER BY kind",
    )
    .bind(rig.tenant)
    .fetch_all(&pool)
    .await?;
    let [f, p] = rows.as_slice() else {
        anyhow::bail!("{} carried rows", rows.len());
    };
    let text = |row: &PgRow, column: &str| row.try_get::<Option<String>, _>(column);
    let amount = |row: &PgRow, column: &str| row.try_get::<Option<Decimal>, _>(column);
    let scope = Some(format!("cw-{}", rig.tenant));
    let common = |row: &PgRow, leg: &CarriedLeg| -> Result<bool> {
        let mapped = row.try_get::<Uuid, _>("position_id")? == leg.position_id
            && text(row, "account_scope")? == scope
            && text(row, "symbol")?.as_deref() == Some(SYMBOL)
            && row.try_get::<NaiveDate, _>("cohort_month")? == december()
            && amount(row, "g_b")? == Some(leg.g_b)
            && amount(row, "floor_quote")? == Some(leg.floor)
            && amount(row, "mark_value")? == Some(leg.mark_value)
            && amount(row, "downside")? == Some(leg.downside)
            && amount(row, "gap_bps")? == Some(dec!(10))
            && amount(row, "fee_bps")? == Some(dec!(10))
            && amount(row, "reserve_qty")? == Some(dec!(0.1))
            && amount(row, "admission_charge")? == Some(dec!(1))
            && row.try_get::<Value, _>("exclusions")? == json!([])
            && row.try_get::<Option<Decimal>, _>("prior_month_excess")?.is_none();
        Ok(mapped)
    };
    let (in_flight_leg, leg) = (&carried[0], &carried[1]);
    ensure!(in_flight_leg.position_id == flight && leg.position_id == protected);
    ensure!(common(f, in_flight_leg)? && common(p, leg)?, "rows match the calculus");
    ensure!(text(f, "kind")?.as_deref() == Some("entry_in_flight"));
    ensure!((amount(f, "floor_quote")?, amount(f, "downside")?) == (Some(dec!(-1)), Some(dec!(1))));
    ensure!(!f.try_get::<bool, _>("protected_at_b")? && amount(f, "vwap")?.is_none());
    for column in [
        "stop_order_id",
        "open_after_b",
        "stop_trade_id",
        "stop_live_clock_verdict",
    ] {
        ensure!(text(f, column)?.is_none(), "{column}");
    }
    let protection = leg.protection.as_ref().expect("protected");
    ensure!(text(p, "kind")?.as_deref() == Some("inventory"));
    ensure!(p.try_get::<bool, _>("protected_at_b")? && amount(p, "vwap")? == Some(dec!(100)));
    ensure!(text(p, "stop_order_id")?.as_deref() == Some("8100003"));
    ensure!(text(p, "open_after_b")?.as_deref() == Some("trade_after_b"));
    ensure!(text(p, "stop_trade_id")?.as_deref() == Some("8200009"));
    ensure!(text(p, "stop_live_clock_verdict")?.as_deref() == Some("valid"));
    let live: Option<DateTime<Utc>> = p.try_get("stop_live_seen_at")?;
    ensure!(live == Some(b() - TimeDelta::hours(1)));
    ensure!(amount(p, "trigger_b")? == Some(dec!(90)));
    ensure!(amount(p, "adverse_fill_b")? == Some(protection.floor.adverse_fill));
    ensure!(amount(p, "floor_price_b")? == Some(protection.floor.price));
    for column in [
        "lookup_status",
        "lookup_clock_verdict",
        "cancel_attempt_clock_verdict",
    ] {
        ensure!(text(p, column)?.is_none(), "{column}");
    }
    let (floor_total, downside_total, count): (Decimal, Decimal, i32) = sqlx::query_as(
        "SELECT floor_total, downside_total, carried_count FROM boundary_snapshot_revisions \
         WHERE tenant_id = $1",
    )
    .bind(rig.tenant)
    .fetch_one(&pool)
    .await?;
    ensure!((floor_total, downside_total, count) == (totals.floors, totals.downside, 2));
    let state = rig.state(&pool).await?;
    ensure!(
        state == ("complete".into(), 1, Some(totals.basis), 1, before.4 + 1),
        "{state:?}"
    );
    Ok(())
}

/// The first later month is held while pending or reset is absent, then
/// reads the same positive effective and halt bases from its exact revision.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn first_boundary_validity_requires_the_exact_reset(pool: PgPool) -> Result<()> {
    use crate::{
        boundary::validity::{self, Invalid},
        event_streams::EventStreams,
    };

    let rig = Rig::new(&pool).await?;
    let now = minutes(5);
    let streams = EventStreams::default();
    let read = |month| validity::read(&pool, &rig.accounting, &streams, month, now, ASSETS);
    ensure!(
        read(january()).await.map_err(|e| anyhow::anyhow!("{e}"))?.invalid
            == Some(Invalid::BoundaryPending)
    );

    let mut tx = pool.begin().await?;
    sqlx::query(BOUNDS).execute(&mut *tx).await?;
    let key = participate(&mut tx).await?;
    let version = rig.accounting.advance_participating(&mut tx, &key).await?.unwrap();
    let context =
        read_context(&mut tx, &key, &rig.accounting, january(), valid(now), ASSETS).await?;
    let mark = dec!(97000.5);
    let computed = snapshot(context.quote_b, &[], &context.boundary(mark).unwrap()).unwrap();
    let mut evidence = evidence(now, rig.sample, version);
    evidence.digest = Digest { fills: 0, flows: 0, legs: 0 };
    write_snapshot_completion(&mut tx, &key, &rig.accounting, &Completion {
        context: &context,
        mark,
        candidates: &[],
        snapshot: &computed,
        legs: &[],
        evidence: &evidence,
    })
    .await?;
    tx.commit().await?;
    ensure!(
        read(january()).await.map_err(|e| anyhow::anyhow!("{e}"))?.invalid
            == Some(Invalid::MissingReset)
    );

    // A stored pointer by itself does not show that the projector applied it.
    sqlx::query(
        "UPDATE public.boundary_snapshots SET reset_revision = 1, reset_basis = 1805,
        published_revision = 1, published_basis = 1805 WHERE tenant_id = $1",
    )
    .bind(rig.tenant)
    .execute(&pool)
    .await?;
    ensure!(
        read(january()).await.map_err(|e| anyhow::anyhow!("{e}"))?.invalid
            == Some(Invalid::MissingReset)
    );

    // The cutover month's prior zero projection provides the approved model
    // inherited by the real reset projector. The pointer above is a fixture;
    // 8p-6 will produce the pointer and append atomically in the rehearsal.
    sqlx::query("INSERT INTO public.monthly_state (year, month, capital_base, monthly_budget_model, boundary_reset_at)
        VALUES (2026, 12, 0, 'net_from_start_non_expanding_v1', $1)")
        .bind(cut()).execute(&pool).await?;
    let reset = robson_domain::Event::MonthBoundaryReset {
        capital_base: dec!(1805),
        carried_positions_risk: Decimal::ZERO,
        month: 1,
        year: 2027,
        timestamp: now,
    };
    let stream = "system:month_boundary:2027-01";
    let command = super::super::reset_command_id(SPOT, 2027, 1);
    let event = robson_eventlog::Event::new(
        rig.tenant,
        stream,
        reset.event_type(),
        serde_json::to_value(&reset)?,
    )
    .with_command_id(command);
    let event_id = robson_eventlog::append_event(&pool, stream, None, event).await?;
    ensure!(
        read(january()).await.map_err(|e| anyhow::anyhow!("{e}"))?.invalid
            == Some(Invalid::MissingReset)
    );
    let mut connection = pool.acquire().await?;
    let envelope = sqlx::query_as(super::super::ENVELOPE)
        .bind(event_id)
        .fetch_one(&mut *connection)
        .await?;
    robson_projector::apply::apply_month_boundary_reset_on(
        &mut connection,
        &envelope,
        &rig.accounting,
    )
    .await?;
    drop(connection);
    let exact = read(january()).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    ensure!(
        exact.invalid.is_none()
            && exact.effective_basis == Some(dec!(1805))
            && exact.halt_basis == Some(dec!(1805)),
        "{exact:?}"
    );
    let december = read(december()).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    ensure!(december.invalid == Some(Invalid::Basis), "{december:?}");
    sqlx::query(
        "UPDATE public.monthly_state SET capital_base = 1806 WHERE year = 2027 AND month = 1",
    )
    .execute(&pool)
    .await?;
    ensure!(
        read(january()).await.map_err(|e| anyhow::anyhow!("{e}"))?.invalid == Some(Invalid::Basis)
    );
    Ok(())
}

/// A stored revision whose digest no longer equals the ledger's census
/// must refuse before it can qualify the reset.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn first_boundary_validity_recounts_the_revision_inputs(pool: PgPool) -> Result<()> {
    use crate::{
        boundary::validity::{self, Invalid},
        event_streams::EventStreams,
    };

    let rig = Rig::new(&pool).await?;
    let now = minutes(5);
    let (_, written) = rig.complete(&pool, now, dec!(97000.5), None, |_| {}).await?;
    written?;
    let validity =
        validity::read(&pool, &rig.accounting, &EventStreams::default(), january(), now, ASSETS)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
    ensure!(validity.invalid == Some(Invalid::ChangedInputs), "{validity:?}");
    Ok(())
}

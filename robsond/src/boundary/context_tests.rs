//! 8p-5 context proofs (8p PLAN-r3 §6.5 steps 3 to 5). Pure: every refusal
//! of the clock, the row, the barrier and the cash read, on one good row.
//! PostgreSQL 16: a zero activation basis yields the anchor's `quote_B`; an
//! anchor at exactly B is not B's, and a foreign cutover's anchor refuses; a
//! complete or missing snapshot, a stalled leg, an impaired `E(B)` and open
//! missing cash before B refuse without a write; a reopened snapshot reuses
//! its stored mark; only the snapshot row is locked. Fixture rows are
//! written directly: their writers are 8m's, 8l-3's and 8p-2's.
use anyhow::{ensure, Result};
use chrono::TimeZone as _;
use robson_exec::venue::{AccountKind, VenueId};
use rust_decimal_macros::dec;
use sqlx::PgPool;

use super::*;
use crate::{
    balance_accounting::{GenerationCell, BOUNDS},
    venue_ledger_store::{cash::ExpectedQuote, settlement::UnsettledLegs},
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

fn now() -> RobsonTime {
    valid(b() + TimeDelta::minutes(5))
}

// ---- pure ----

const CUTOVER: Uuid = Uuid::from_u128(0xc0);
const ANCHOR: Uuid = Uuid::from_u128(0xa0);

fn good_row() -> ContextRow {
    ContextRow {
        as_of: b(),
        state: "pending".into(),
        revision: 0,
        reopen_count: 0,
        budget_model: "net_from_start_non_expanding_v1".into(),
        cutover_id: Some(CUTOVER),
        activation_month: NaiveDate::from_ymd_opt(2026, 12, 1),
        activation_as_of: Some(cut()),
        activation_basis: Some(Decimal::ZERO),
        cutover_anchor_id: Some(ANCHOR),
        cutover_anchor_as_of: Some(cut()),
        stored_mark: None,
        anchor_id: Some(ANCHOR),
        anchor_as_of: Some(cut()),
        anchor_kind: Some("cutover".into()),
        anchor_cutover_id: Some(CUTOVER),
    }
}

fn scoped(row: ContextRow) -> Result<Scoped, Refusal> {
    qualify_row(&[row], b(), january(), now())
}

fn settled() -> SettlementBarrier {
    SettlementBarrier {
        unsettled: UnsettledLegs::default(),
        life_meets_month: false,
        invalidations: 0,
        not_begun: false,
    }
}

fn cash(value: Option<Decimal>) -> CashState {
    CashState {
        expected: ExpectedQuote {
            anchor: Some((ANCHOR, cut())),
            impaired: false,
            value,
        },
        impaired_now: false,
        defined_now: true,
        expected_now: None,
        open_missing: false,
        missing_before_t: false,
        withdrawal_fence: false,
        effective_minimum: None,
    }
}

#[test]
fn the_clock_must_be_valid_at_b_plus_60_s() {
    assert_eq!(qualify_clock(january(), valid(b() + TimeDelta::seconds(60))).ok(), Some(b()));
    let early = valid(b() + TimeDelta::seconds(59));
    let unproven = RobsonTime {
        verdict: Some(ClockVerdict::Invalid),
        ..now()
    };
    let null = RobsonTime { verdict: None, ..now() };
    for refused in [early, unproven, null] {
        assert!(matches!(qualify_clock(january(), refused), Err(Refusal::Clock)), "{refused:?}");
    }
    let second = NaiveDate::from_ymd_opt(2027, 1, 2).unwrap();
    assert!(matches!(qualify_clock(second, now()), Err(Refusal::Clock)));
}

#[test]
fn a_pending_row_with_a_zero_basis_fetches_the_kline() {
    let scoped = scoped(good_row()).unwrap();
    assert_eq!((scoped.revision, scoped.reopen_seq), (1, None));
    assert_eq!(scoped.mark, Mark::Fetch { month: january(), now: now() });
    assert_eq!(scoped.anchor, (ANCHOR, cut()));
    assert_eq!(scoped.activation.basis, Decimal::ZERO);
    // quote_B is E(B), the anchor's quote, not the zero basis.
    assert_eq!(qualify_cash(&scoped, &cash(Some(dec!(1805)))).unwrap(), dec!(1805));
}

#[test]
fn a_reopened_row_reuses_its_stored_mark() {
    let row = ContextRow {
        state: "reopened".into(),
        revision: 1,
        reopen_count: 1,
        stored_mark: Some(dec!(97000.5)),
        ..good_row()
    };
    let scoped = scoped(row.clone()).unwrap();
    assert_eq!((scoped.revision, scoped.reopen_seq), (2, Some(1)));
    assert_eq!(scoped.mark, Mark::Stored(dec!(97000.5)));
    let unmarked = ContextRow { stored_mark: None, ..row };
    assert!(matches!(self::scoped(unmarked), Err(Refusal::Snapshot)));
}

#[test]
fn a_held_or_inconsistent_row_refuses() {
    assert!(matches!(qualify_row(&[], b(), january(), now()), Err(Refusal::NoSnapshot)));
    let twice = qualify_row(&[good_row(), good_row()], b(), january(), now());
    assert!(matches!(twice, Err(Refusal::Activation)), "two certified activations");
    let complete = ContextRow {
        state: "complete".into(),
        revision: 1,
        ..good_row()
    };
    assert!(matches!(scoped(complete), Err(Refusal::NotOwed(state)) if state == "complete"));
    let marked = ContextRow { stored_mark: Some(dec!(1)), ..good_row() };
    let moved = ContextRow {
        as_of: b() + TimeDelta::days(1),
        ..good_row()
    };
    for refused in [marked, moved, ContextRow { revision: 1, ..good_row() }] {
        assert!(matches!(scoped(refused), Err(Refusal::Snapshot)));
    }
    let model = ContextRow {
        budget_model: "hwm_v1".into(),
        ..good_row()
    };
    assert!(matches!(scoped(model), Err(Refusal::Model(_))));
}

#[test]
fn only_the_certified_activation_before_b_scopes_the_boundary() {
    let refused = [
        ContextRow { cutover_id: None, ..good_row() },
        ContextRow { activation_as_of: None, ..good_row() },
        ContextRow { cutover_anchor_id: None, ..good_row() },
        // The activation's month is K itself, or its anchor is not at its as_of.
        ContextRow {
            activation_month: Some(january()),
            ..good_row()
        },
        ContextRow {
            cutover_anchor_as_of: Some(cut() + TimeDelta::seconds(1)),
            ..good_row()
        },
    ];
    for row in refused {
        assert!(matches!(scoped(row.clone()), Err(Refusal::Activation)), "{row:?}");
    }
}

#[test]
fn a_same_cut_or_foreign_anchor_refuses() {
    let later = cut() + TimeDelta::days(3);
    let reanchor = ContextRow {
        anchor_id: Some(Uuid::from_u128(0xa1)),
        anchor_as_of: Some(later),
        anchor_kind: Some("reanchor".into()),
        anchor_cutover_id: None,
        ..good_row()
    };
    assert_eq!(scoped(reanchor.clone()).unwrap().anchor, (Uuid::from_u128(0xa1), later));
    let refused = [
        ContextRow {
            anchor_id: None,
            anchor_as_of: None,
            ..good_row()
        },
        // An anchor at exactly B is not B's.
        ContextRow {
            anchor_as_of: Some(b()),
            ..reanchor.clone()
        },
        // Another cutover's anchor, after the certified one.
        ContextRow {
            anchor_kind: Some("cutover".into()),
            anchor_cutover_id: Some(Uuid::from_u128(0xc1)),
            ..reanchor.clone()
        },
        // A re-anchor not after the certified activation.
        ContextRow {
            anchor_as_of: Some(cut()),
            ..reanchor.clone()
        },
        ContextRow {
            anchor_id: Some(Uuid::from_u128(0xa1)),
            ..good_row()
        },
    ];
    for row in refused {
        assert!(matches!(scoped(row.clone()), Err(Refusal::Anchor)), "{row:?}");
    }
    // E(B) on any other anchor than the context's.
    let scoped = scoped(good_row()).unwrap();
    let mut moved = cash(Some(dec!(1805)));
    moved.expected.anchor = Some((Uuid::from_u128(0xa1), later));
    assert!(matches!(qualify_cash(&scoped, &moved), Err(Refusal::Anchor)));
}

#[test]
fn a_stalled_venue_impaired_or_missing_cash_refuses() {
    let mut stalled = settled();
    stalled.unsettled.total = 1;
    stalled.unsettled.provisional_fee = 1;
    assert!(matches!(qualify_barrier(&stalled), Err(Refusal::Unsettled(1))));
    // Month invalidity alone is the V-checks' (8p-8), not the barrier's.
    assert!(qualify_barrier(&SettlementBarrier { invalidations: 1, ..settled() }).is_ok());
    let scoped = scoped(good_row()).unwrap();
    let mut impaired = cash(None);
    impaired.expected.impaired = true;
    let missing = CashState {
        open_missing: true,
        missing_before_t: true,
        ..cash(Some(dec!(1805)))
    };
    let open_after = CashState {
        open_missing: true,
        ..cash(Some(dec!(1805)))
    };
    assert!(matches!(qualify_cash(&scoped, &impaired), Err(Refusal::Impaired)));
    assert!(matches!(qualify_cash(&scoped, &cash(None)), Err(Refusal::Undefined)));
    assert!(matches!(qualify_cash(&scoped, &missing), Err(Refusal::MissingCash)));
    assert_eq!(qualify_cash(&scoped, &open_after).unwrap(), dec!(1805), "V5 alone is not V6");
}

#[test]
fn a_stored_mark_admits_no_other() {
    let context = |mark| BoundaryContext {
        month: january(),
        b: b(),
        revision: 2,
        reopen_seq: Some(1),
        activation: scoped(good_row()).unwrap().activation,
        anchor: (ANCHOR, cut()),
        quote_b: dec!(1805),
        mark,
        barrier: settled(),
        cash: cash(Some(dec!(1805))),
    };
    let stored = context(Mark::Stored(dec!(97000)));
    assert_eq!(stored.boundary(dec!(97000)), Boundary::new(january(), dec!(97000)));
    assert_eq!(stored.boundary(dec!(97001)), None);
    let fetched = context(Mark::Fetch { month: january(), now: now() });
    assert!(fetched.boundary(dec!(97001)).is_some() && fetched.boundary(dec!(0)).is_none());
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
    cutover: Uuid,
    anchor: Uuid,
}

impl Rig {
    async fn new(pool: &PgPool, model: &str) -> Result<Self> {
        let (tenant, epoch, sample) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        sqlx::query(
            "INSERT INTO accounting_state (tenant_id,venue_id,budget_model) VALUES ($1,$2,$3)",
        )
        .bind(tenant)
        .bind(SPOT)
        .bind(model)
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
            cutover: Uuid::nil(),
            anchor: Uuid::nil(),
        };
        (rig.cutover, rig.anchor) = rig.cutover_anchor(pool, cut(), dec!(1805)).await?;
        sqlx::query(
            "INSERT INTO activation_bases (tenant_id, venue_id, cutover_id, month, previous_basis, \
             quote_total, basis, state, created_at) \
             VALUES ($1, $2, $3, '2026-12-01', 0, 1805, 0, 'pending', $4 - INTERVAL '1 hour')",
        )
        .bind(tenant).bind(SPOT).bind(rig.cutover).bind(cut())
        .execute(pool).await?;
        sqlx::query(
            "UPDATE activation_bases SET state = 'certified', certified_at = $2, as_of = $2 \
             WHERE cutover_id = $1",
        )
        .bind(rig.cutover)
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

    /// A cutover run and its anchor, observed at `as_of` on the hull
    /// [as_of − 10 s, as_of + 500 ms].
    async fn cutover_anchor(
        &self,
        pool: &PgPool,
        as_of: DateTime<Utc>,
        quote: Decimal,
    ) -> Result<(Uuid, Uuid)> {
        let (cutover, anchor) = (Uuid::now_v7(), Uuid::now_v7());
        sqlx::query(include_str!("../../tests/fixtures/cutover_run.sql"))
            .bind(SPOT)
            .bind(self.tenant)
            .bind(cutover)
            .execute(pool)
            .await?;
        self.observed(pool, anchor, "cutover", Some(cutover), as_of, quote).await?;
        Ok((cutover, anchor))
    }

    async fn observed(
        &self,
        pool: &PgPool,
        id: Uuid,
        kind: &str,
        cutover: Option<Uuid>,
        as_of: DateTime<Utc>,
        quote: Decimal,
    ) -> Result<()> {
        sqlx::query("INSERT INTO cash_anchors (anchor_id,tenant_id,venue_id,kind,cutover_id,quote,as_of,send_at,receive_at,u_ns,sample_id,epoch_id,interval_start,interval_end,depends_start,depends_end)
            VALUES ($1,$2,'binance:spot',$3,$4,$5,$6,$6+interval '150 ms',$6+interval '350 ms',150000000,$7,$8,$6,$6+interval '500 ms',$6-interval '10 s',$6+interval '500 ms')")
            .bind(id).bind(self.tenant).bind(kind).bind(cutover).bind(quote).bind(as_of).bind(self.sample).bind(self.epoch)
            .execute(pool).await?;
        Ok(())
    }

    /// A discovered order's buy at `time`: no `E` flow, but late evidence.
    async fn foreign_fill(&self, pool: &PgPool, id: &str, time: DateTime<Utc>) -> Result<()> {
        let scope = format!("ctx-{}", self.tenant);
        sqlx::query("INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,last_client_order_id,owner,side,order_type,orig_qty,status,phase,executed_cum,fills_qty,last_checked_at,live_seen_at,terminal_seen_at)
            VALUES ('binance:spot',$1,$2,$3,$4,$3,$3,'discovered','BUY','MARKET',0.1,'FILLED','terminal',0.1,0.1,$5,$5,$5)")
            .bind(&scope).bind(SYMBOL).bind(id).bind(self.tenant).bind(time)
            .execute(pool).await?;
        sqlx::query("INSERT INTO order_fills VALUES ('binance:spot',$1,$2,$3,$3,$4,100,0.1,10,0,'BTC',$5,$5)")
            .bind(&scope).bind(SYMBOL).bind(id).bind(self.tenant).bind(time)
            .execute(pool).await?;
        Ok(())
    }

    /// A leg whose buy fee is not final: the venue is unsettled.
    async fn stalled_leg(&self, pool: &PgPool) -> Result<()> {
        let (leg, admission, scope) =
            (Uuid::now_v7(), Uuid::now_v7(), format!("ctx-{}", self.tenant));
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

    /// An open missing discrepancy (Δ −100, a clean sighting a minute after
    /// [`cut`]) whose checkpoint cut is [`cut`], before B.
    async fn missing_cash(&self, pool: &PgPool) -> Result<()> {
        let id = Uuid::now_v7();
        let first = cut() + TimeDelta::minutes(1);
        sqlx::query("INSERT INTO cash_discrepancies (discrepancy_id,tenant_id,venue_id,direction,state,first_send_at,first_receive_at,first_u_ns,first_sample_id,first_epoch_id,first_interval_start,first_interval_end,first_delta,checkpoint_cut,checkpoint_interval_start,checkpoint_interval_end,opened_version,last_seen_at,min_delta,closed_at)
            VALUES ($1,$2,'binance:spot','missing','open',$3+interval '150 ms',$3+interval '350 ms',150000000,$4,$5,$3,$3+interval '500 ms',-100,$6,$6,$6+interval '500 ms',1,$3+interval '350 ms',-100,NULL)")
            .bind(id).bind(self.tenant).bind(first).bind(self.sample).bind(self.epoch).bind(cut())
            .execute(pool).await?;
        sqlx::query("INSERT INTO cash_sightings VALUES ($1,1,$2,'binance:spot',$3+interval '150 ms',$3+interval '350 ms',150000000,$4,$5,$3,$3+interval '500 ms',-100)")
            .bind(id).bind(self.tenant).bind(first).bind(self.sample).bind(self.epoch)
            .execute(pool).await?;
        Ok(())
    }

    /// January completed at revision 1 (mark 97000.5), then reopened.
    async fn reopen(&self, pool: &PgPool) -> Result<()> {
        sqlx::query("INSERT INTO boundary_snapshot_revisions (tenant_id,venue_id,month,revision,as_of,anchor_id,anchor_as_of,quote_b,mark_price,mark_kline_open_time,mark_kline_close_time,floor_total,downside_total,basis,carried_count,budget_model,completed_version,evidence_hash,d_fills,d_flows,d_legs,reason,reopen_seq,computed_at,computed_clock_sample_id,computed_clock_wall_delta_ms,computed_clock_mono_delta_ms,computed_clock_verdict)
            VALUES ($1,'binance:spot',$2,1,$3,$4,$5,1805,97000.5,$3-interval '60 s',$3-interval '1 ms',0,0,1805,0,'net_from_start_non_expanding_v1',1,repeat('0',64),0,0,0,'initial',NULL,$3+interval '5 minutes',$6,0,0,'valid')")
            .bind(self.tenant).bind(january()).bind(b()).bind(self.anchor).bind(cut()).bind(self.sample)
            .execute(pool).await?;
        self.complete(pool).await?;
        sqlx::query(
            "UPDATE boundary_snapshots SET state='reopened', reopen_count=1 WHERE tenant_id=$1",
        )
        .bind(self.tenant)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// January completed at revision 1, basis 1805.
    async fn complete(&self, pool: &PgPool) -> Result<()> {
        sqlx::query("UPDATE boundary_snapshots SET state='complete', revision=1, effective_basis=1805, completed_at=$2 WHERE tenant_id=$1")
            .bind(self.tenant).bind(b() + TimeDelta::minutes(5)).execute(pool).await?;
        Ok(())
    }

    /// The context on a bounded transaction, rolled back after.
    async fn read(&self, pool: &PgPool) -> Result<Result<BoundaryContext, Refusal>> {
        let mut tx = pool.begin().await?;
        sqlx::query(BOUNDS).execute(&mut *tx).await?;
        let key = robson_eventlog::certificate::participate(&mut tx).await?;
        let read = read_context(&mut tx, &key, &self.accounting, january(), now(), ASSETS).await;
        tx.rollback().await?;
        Ok(read)
    }

    /// January's snapshot state, its revision count and the venue's version:
    /// a refusal moves none of them.
    async fn written(&self, pool: &PgPool) -> Result<(String, i64, i64)> {
        Ok(sqlx::query_as(
            "SELECT s.state, (SELECT count(*) FROM boundary_snapshot_revisions r WHERE r.tenant_id = $1), \
             a.version FROM boundary_snapshots s JOIN accounting_state a USING (tenant_id, venue_id) \
             WHERE s.tenant_id = $1",
        )
        .bind(self.tenant)
        .fetch_one(pool)
        .await?)
    }
}

/// ZB test 4 on the context: a zero activation basis, no leg and no flow,
/// so quote_B is the cutover anchor's quote, the revision is 1 and the mark
/// is the kline's. Only the snapshot row is locked, and nothing is written.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn zero_base_yields_the_anchor_quote_b(pool: PgPool) -> Result<()> {
    let rig = Rig::new(&pool, "net_from_start_non_expanding_v1").await?;
    let before = rig.written(&pool).await?;
    let mut tx = pool.begin().await?;
    sqlx::query(BOUNDS).execute(&mut *tx).await?;
    let key = robson_eventlog::certificate::participate(&mut tx).await?;
    let context = read_context(&mut tx, &key, &rig.accounting, january(), now(), ASSETS).await?;
    ensure!(
        context.quote_b == dec!(1805) && context.activation.basis == Decimal::ZERO,
        "{context:?}"
    );
    ensure!(context.anchor == (rig.anchor, cut()) && context.activation.cutover_id == rig.cutover);
    ensure!((context.revision, context.reopen_seq, context.b) == (1, None, b()));
    ensure!(context.mark == Mark::Fetch { month: january(), now: now() });
    // Under the open transaction: the snapshot row is locked, the activation,
    // the anchor and the accounting row are not.
    let mut other = pool.acquire().await?;
    let nowait =
        |table: &str| format!("SELECT 1 FROM {table} WHERE tenant_id = $1 FOR UPDATE NOWAIT");
    let locked = sqlx::query(&nowait("boundary_snapshots"))
        .bind(rig.tenant)
        .fetch_all(&mut *other)
        .await;
    let code = locked
        .err()
        .and_then(|e| e.as_database_error().and_then(|d| d.code().map(|c| c.to_string())));
    ensure!(code.as_deref() == Some("55P03"), "the snapshot row is held: {code:?}");
    for table in ["activation_bases", "cash_anchors", "accounting_state"] {
        sqlx::query(&nowait(table)).bind(rig.tenant).fetch_all(&mut *other).await?;
    }
    tx.rollback().await?;
    ensure!(rig.written(&pool).await? == before, "the read writes nothing");
    Ok(())
}

/// An anchor at exactly B is not B's: the context rests on the cutover
/// anchor. A re-anchor after the activation is in scope; another cutover's
/// anchor, the latest before B, refuses.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn same_cut_or_foreign_anchor_refuses(pool: PgPool) -> Result<()> {
    let rig = Rig::new(&pool, "net_from_start_non_expanding_v1").await?;
    rig.observed(&pool, Uuid::now_v7(), "reanchor", None, b(), dec!(9999)).await?;
    let context = rig.read(&pool).await??;
    ensure!(
        context.anchor == (rig.anchor, cut()) && context.quote_b == dec!(1805),
        "{context:?}"
    );
    let later = cut() + TimeDelta::days(3);
    let reanchor = Uuid::now_v7();
    rig.observed(&pool, reanchor, "reanchor", None, later, dec!(1700)).await?;
    let context = rig.read(&pool).await??;
    ensure!(
        context.anchor == (reanchor, later) && context.quote_b == dec!(1700),
        "{context:?}"
    );
    let before = rig.written(&pool).await?;
    rig.cutover_anchor(&pool, later + TimeDelta::days(1), dec!(5000)).await?;
    let refused = rig.read(&pool).await?;
    ensure!(matches!(refused, Err(Refusal::Anchor)), "{refused:?}");
    ensure!(rig.written(&pool).await? == before);
    Ok(())
}

/// A complete or missing snapshot, an unapproved model, a stalled leg and an
/// impaired E(B) each refuse, writing nothing.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn stalled_or_held_state_refuses_without_a_write(pool: PgPool) -> Result<()> {
    let model = Rig::new(&pool, "hwm_v1").await?;
    ensure!(matches!(model.read(&pool).await?, Err(Refusal::Model(_))));

    let stalled = Rig::new(&pool, "net_from_start_non_expanding_v1").await?;
    stalled.stalled_leg(&pool).await?;
    let before = stalled.written(&pool).await?;
    let refused = stalled.read(&pool).await?;
    ensure!(matches!(refused, Err(Refusal::Unsettled(1))), "{refused:?}");
    ensure!(stalled.written(&pool).await? == before);

    let impaired = Rig::new(&pool, "net_from_start_non_expanding_v1").await?;
    impaired
        .foreign_fill(&pool, "8005001", cut() + TimeDelta::milliseconds(200))
        .await?;
    let refused = impaired.read(&pool).await?;
    ensure!(matches!(refused, Err(Refusal::Impaired)), "{refused:?}");

    let held = Rig::new(&pool, "net_from_start_non_expanding_v1").await?;
    held.complete(&pool).await?;
    let before = held.written(&pool).await?;
    let refused = held.read(&pool).await?;
    ensure!(
        matches!(&refused, Err(Refusal::NotOwed(state)) if state == "complete"),
        "{refused:?}"
    );
    ensure!(held.written(&pool).await? == before);
    let mut tx = pool.begin().await?;
    sqlx::query(BOUNDS).execute(&mut *tx).await?;
    let key = robson_eventlog::certificate::participate(&mut tx).await?;
    let february = NaiveDate::from_ymd_opt(2027, 2, 1).unwrap();
    let late = valid(utc("2027-02-01T00:05:00Z"));
    let missing = read_context(&mut tx, &key, &held.accounting, february, late, ASSETS).await;
    ensure!(matches!(missing, Err(Refusal::NoSnapshot)), "{missing:?}");
    tx.rollback().await?;
    Ok(())
}

/// V6: open missing cash with a clean sighting and a checkpoint cut before B
/// refuses.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn open_missing_cash_before_b_refuses(pool: PgPool) -> Result<()> {
    let rig = Rig::new(&pool, "net_from_start_non_expanding_v1").await?;
    rig.missing_cash(&pool).await?;
    let before = rig.written(&pool).await?;
    let refused = rig.read(&pool).await?;
    ensure!(matches!(refused, Err(Refusal::MissingCash)), "{refused:?}");
    ensure!(rig.written(&pool).await? == before);
    Ok(())
}

/// A reopened snapshot computes revision 2 after reopening 1, on revision
/// 1's stored mark.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_reopened_snapshot_reuses_its_stored_mark(pool: PgPool) -> Result<()> {
    let rig = Rig::new(&pool, "net_from_start_non_expanding_v1").await?;
    rig.reopen(&pool).await?;
    let context = rig.read(&pool).await??;
    ensure!((context.revision, context.reopen_seq) == (2, Some(1)), "{context:?}");
    ensure!(context.mark == Mark::Stored(dec!(97000.5)) && context.quote_b == dec!(1805));
    Ok(())
}

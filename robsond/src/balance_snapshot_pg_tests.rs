//! 8l-8a2 proofs (DESIGN-r6 §6, 8l-8a). Pure: the memory verdict of steps 1
//! and 11. PostgreSQL 16: a certified cutover month of basis 1805 read whole;
//! a writer at every point of the read; the memory end checks against the
//! gate; each reason alone; the carried-leg rule (D2′); the proven-unsent
//! exclusion by identity (D3′) and the durable proven-unsent leg (§2.4); no
//! row lock; the client deadline. Fixture rows are written directly: their
//! writers are 8m's, 8l-3's, 8p's and 8l-7's.
use std::sync::Arc;

use anyhow::{anyhow, ensure, Result};
use chrono::TimeZone as _;
use robson_exec::{
    gate::IncidentReason,
    order_journal::OrderJournal,
    venue::{AccountKind, VenueId},
};
use robson_testkit::db_proxy::{DbProxy, ProxyMode};
use rust_decimal_macros::dec;
use serde_json::Value;
use sqlx::{postgres::PgPoolOptions, PgPool, Row as _};
use tokio::sync::{mpsc, oneshot};

use super::*;
use crate::{
    balance_accounting::GenerationCell,
    event_streams::{ManagedStream, Suspended},
    venue_ledger_store::{settlement::read_settlement, valuation::VALUATION_FACTS},
};

const SPOT: &str = VenueId::BINANCE_SPOT;
const SYMBOL: &str = "BTCUSDT"; // A labelled fixture pair, never a policy restriction.
const ASSETS: &[CommissionAssets<'static>] = &[CommissionAssets {
    symbol: SYMBOL,
    base: "BTC",
    quote: "USDT",
}];
const MARKS: &[(&str, Decimal)] = &[(SYMBOL, dec!(80000))];
static TRADES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(7_000_000);

fn december() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 1).unwrap()
}

/// The cutover anchor's and the certified activation's `as_of`.
fn cut() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 15, 12, 0, 0).unwrap()
}

/// The snapshot's `now`, in the activation month.
fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap()
}

fn december_clock() -> DateTime<Utc> {
    now()
}

fn january_clock() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 1).unwrap()
}

// ---- pure ----

fn marks(generation: u64, pending: PendingEvidence) -> InvalidityMarks {
    InvalidityMarks { generation, pending }
}

fn memory(start: InvalidityMarks, end: InvalidityMarks, suspended: bool) -> Memory {
    Memory {
        start,
        end,
        suspended,
        clock_month: december(),
    }
}

/// Each memory reason alone, and pending at either end: the end check's
/// generation, the capture's pending read and the end's pending read are
/// each the only reason in one case.
#[test]
fn every_memory_reason_stands_alone() {
    use PendingEvidence::{Clear, Pending, Unbound};
    let clear = marks(7, Clear);
    assert!(memory_reasons(&memory(clear, clear, false)).is_empty());
    assert!(memory_reasons(&memory(marks(7, Unbound), marks(7, Unbound), false)).is_empty());
    assert_eq!(memory_reasons(&memory(clear, marks(8, Clear), false)), [SnapshotInvalid::Moved]);
    assert_eq!(memory_reasons(&memory(marks(7, Pending), clear, false)), [
        SnapshotInvalid::Pending
    ]);
    assert_eq!(memory_reasons(&memory(clear, marks(7, Pending), false)), [
        SnapshotInvalid::Pending
    ]);
    assert_eq!(memory_reasons(&memory(clear, clear, true)), [SnapshotInvalid::Suspended]);
}

/// The source fence (DESIGN-r6 §6 test 10): the snapshot names no
/// position-account reader and no peak.
#[test]
fn the_snapshot_reads_no_legacy_budget_source() {
    let source = include_str!("balance_snapshot.rs");
    for forbidden in [
        "closed_positions_in_month",
        "robson_month_net",
        "find_risk_open",
        "resolve_latent_risk_for_positions",
        "month_peak_net",
        "governed_monthly_realized_loss",
        "load_monthly_state",
    ] {
        assert!(!source.contains(forbidden), "{forbidden}");
    }
}

/// D3′: the shared barrier keeps its seven binds and the one empty marker;
/// only the snapshot's copy binds `$8`.
#[test]
fn only_the_snapshots_barrier_binds_the_proven_unsent_set() {
    use crate::venue_ledger_store::settlement::{
        PROVEN_UNSENT_MARKER, SETTLEMENT_BARRIER, SETTLEMENT_EXCLUDING,
    };
    assert_eq!(SETTLEMENT_BARRIER.matches(PROVEN_UNSENT_MARKER).count(), 1);
    assert!(!SETTLEMENT_BARRIER.contains("$8"));
    assert_eq!(SETTLEMENT_EXCLUDING.matches(PROVEN_UNSENT_MARKER).count(), 0);
    assert_eq!(SETTLEMENT_EXCLUDING.matches("$8::uuid[]").count(), 1);
}

// ---- PostgreSQL 16 ----

/// A tenant's balance venue whose cutover month, December 2026, is
/// certified at basis 1805 on its observed anchor of quote 1805, with
/// `monthly_state` carrying that basis under net-from-start, and the scope
/// bound to uid 4242.
pub(crate) struct Rig {
    pub(crate) pool: PgPool,
    pub(crate) accounting: BalanceAccounting,
    pub(crate) tenant: Uuid,
    anchor: Uuid,
    sample: Uuid,
    epoch: Uuid,
    streams: EventStreams,
    journal: OrderJournal,
}

impl Rig {
    pub(crate) async fn new(pool: PgPool) -> Result<Self> {
        let (tenant, epoch, sample) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let (cutover, anchor) = (Uuid::now_v7(), Uuid::now_v7());
        sqlx::query("SELECT create_event_log_partitions(3)").execute(&pool).await?;
        let mut tx = pool.begin().await?;
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO accounting_state (tenant_id,venue_id,budget_model) \
             VALUES ($1,$2,'net_from_start_non_expanding_v1')",
        )
        .bind(tenant)
        .bind(SPOT)
        .execute(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO process_epochs (epoch_id,tenant_id,binary_version) VALUES ($1,$2,'8l-8a2-fixture')")
            .bind(epoch).bind(tenant).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO clock_samples (sample_id,tenant_id,venue_id,process_epoch,clock_domain,send_wall_seconds,send_wall_nanoseconds,send_tick_before,send_tick_after,receive_wall_seconds,receive_wall_nanoseconds,receive_tick_before,receive_tick_after,server_ms,theta2_ns,r_low_ns,r_high_ns,u2_ns,numeric_verdict,numeric_failures,algorithm_version,recorded_at) VALUES ($1,$2,'binance:spot',$3,ROW('boottime',$4::uuid,0,0)::budget_clock_domain_v38,1794614400,0,0,0,1794614400,0,0,0,0,-3589228800000000000,0,0,3589228800200000000,'invalid',1,1,now())")
            .bind(sample).bind(tenant).bind(epoch).bind(Uuid::now_v7())
            .execute(&mut *tx).await?;
        sqlx::query(include_str!("../tests/fixtures/cutover_run.sql"))
            .bind(SPOT)
            .bind(tenant)
            .bind(cutover)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO cash_anchors (anchor_id,tenant_id,venue_id,kind,cutover_id,quote,as_of,send_at,receive_at,u_ns,sample_id,epoch_id,interval_start,interval_end,depends_start,depends_end)
            VALUES ($1,$2,'binance:spot','cutover',$3,1805,$4,$4+interval '150 ms',$4+interval '350 ms',150000000,$5,$6,$4,$4+interval '500 ms',$4-interval '10 s',$4+interval '500 ms')")
            .bind(anchor).bind(tenant).bind(cutover).bind(cut()).bind(sample).bind(epoch)
            .execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO activation_bases (tenant_id, venue_id, cutover_id, month, previous_basis, \
             quote_total, basis, state, created_at, certified_at, as_of) \
             VALUES ($1, $2, $3, '2026-12-01', 1805, 1805, 1805, 'certified', $4 - INTERVAL '1 hour', $4, $4)",
        )
        .bind(tenant)
        .bind(SPOT)
        .bind(cutover)
        .bind(cut())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO venue_accounts (venue_id, account_scope, tenant_id, uid, bound_at, cutover_id) \
             VALUES ($1, $2, $3, '4242', $4, $5)",
        )
        .bind(SPOT)
        .bind(robson_exec::order_journal::DEFAULT_ACCOUNT_SCOPE)
        .bind(tenant)
        .bind(cut())
        .bind(cutover)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO monthly_state (year, month, capital_base, monthly_budget_model) \
             VALUES (2026, 12, 1805, 'net_from_start_non_expanding_v1')",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let accounting = BalanceAccounting::for_daemon(
            AccountKind::BalanceAccount,
            tenant,
            &VenueId::new(SPOT),
            &GenerationCell::default(),
        )
        .ok_or_else(|| anyhow!("a balance account"))?;
        Ok(Self {
            pool,
            accounting,
            tenant,
            anchor,
            sample,
            epoch,
            streams: EventStreams::default(),
            journal: OrderJournal::unpersisted(),
        })
    }

    /// One read on `pool` at `now`, with the end check's `clock` and a seam.
    async fn read_on(
        &self,
        pool: &PgPool,
        now: DateTime<Utc>,
        clock: &(dyn Fn() -> DateTime<Utc> + Send + Sync),
        seam: Option<Seam>,
    ) -> Result<BalanceSnapshot, Failure> {
        read(pool, &self.accounting, &self.streams, &self.journal, &SnapshotInputs {
            now,
            assets: ASSETS,
            marks: MARKS,
            clock,
            seam,
        })
        .await
    }

    async fn snapshot_with(
        &self,
        clock: &(dyn Fn() -> DateTime<Utc> + Send + Sync),
        seam: Option<Seam>,
    ) -> Result<BalanceSnapshot, Failure> {
        self.read_on(&self.pool, now(), clock, seam).await
    }

    async fn snapshot(&self) -> Result<BalanceSnapshot> {
        self.snapshot_with(&december_clock, None).await.map_err(|e| anyhow!("{e}"))
    }

    /// A December read paused at `step`, where `during` runs before it
    /// resumes; the read is polled throughout.
    async fn snapshot_around<F, Fut>(&self, step: Step, during: F) -> Result<BalanceSnapshot>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        self.around_on(&self.pool, now(), &december_clock, step, during)
            .await?
            .map_err(|e| anyhow!("{e}"))
    }

    /// [`Self::snapshot_around`] on any pool and clock, keeping the read's
    /// own failure apart from the test's.
    async fn around_on<F, Fut>(
        &self,
        pool: &PgPool,
        at: DateTime<Utc>,
        clock: &(dyn Fn() -> DateTime<Utc> + Send + Sync),
        step: Step,
        during: F,
    ) -> Result<Result<BalanceSnapshot, Failure>>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let (seam, mut paused) = mpsc::unbounded_channel::<(Step, oneshot::Sender<()>)>();
        let reading = self.read_on(pool, at, clock, Some(seam));
        tokio::pin!(reading);
        let mut during = Some(during);
        loop {
            tokio::select! {
                done = &mut reading => return Ok(done),
                Some((reached, resume)) = paused.recv() => {
                    if reached == step {
                        if let Some(during) = during.take() {
                            during().await?;
                        }
                    }
                    let _ = resume.send(());
                }
            }
        }
    }

    /// The month's figures as a fresh, unpaused read gives them.
    async fn cold(&self) -> Result<Figures> {
        Ok(Figures::of(&self.snapshot().await?))
    }

    /// A new open leg of cohort December whose entry is in flight (its
    /// admission's charge of 6.7521 is its latent), with the version bump
    /// its writer makes, in one transaction.
    async fn add_in_flight_leg(&self) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await?;
        insert_leg(&mut tx, self, Uuid::now_v7(), Uuid::now_v7()).await?;
        sqlx::query("UPDATE accounting_state SET version = version + 1 WHERE tenant_id = $1")
            .bind(self.tenant)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// January 2027's snapshot completed at revision 1 on the cutover anchor
    /// (8p-2's and 8p-5's writes, as fixtures): no leg, quote_B 1805, basis
    /// 1805, digest (0, 0, 0).
    pub(crate) async fn complete_january(&self) -> Result<()> {
        let b = Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap();
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO boundary_snapshots (tenant_id, venue_id, month, as_of, state, revision, \
             reopen_count, pending_since) VALUES ($1, $2, '2027-01-01', $3, 'pending', 0, 0, $3)",
        )
        .bind(self.tenant)
        .bind(SPOT)
        .bind(b)
        .execute(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO boundary_snapshot_revisions (tenant_id,venue_id,month,revision,as_of,anchor_id,anchor_as_of,quote_b,mark_price,mark_kline_open_time,mark_kline_close_time,floor_total,downside_total,basis,carried_count,budget_model,completed_version,evidence_hash,d_fills,d_flows,d_legs,reason,reopen_seq,computed_at,computed_clock_sample_id,computed_clock_wall_delta_ms,computed_clock_mono_delta_ms,computed_clock_verdict)
            VALUES ($1,'binance:spot','2027-01-01',1,$2,$3,$4,1805,97000.5,$2-interval '60 s',$2-interval '1 ms',0,0,1805,0,'net_from_start_non_expanding_v1',1,repeat('0',64),0,0,0,'initial',NULL,$2+interval '2 minutes',$5,0,0,'valid')")
            .bind(self.tenant).bind(b).bind(self.anchor).bind(cut()).bind(self.sample)
            .execute(&mut *tx).await?;
        sqlx::query(
            "UPDATE boundary_snapshots SET state = 'complete', revision = 1, effective_basis = 1805, \
             completed_at = $2 WHERE tenant_id = $1",
        )
        .bind(self.tenant)
        .bind(b + chrono::TimeDelta::minutes(2))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// A December leg that traded (v16 §3.7.2's control leg, dated in
    /// December): Q 10 at C 1000 (B 0.1, X 9) filled in one entry trade, 2
    /// sold at 120 (fee 1), 7 held; with the version bump its writers make,
    /// in one transaction. It moves the realized net, unrealized value,
    /// marked inventory, latent and legs at once.
    pub(crate) async fn add_traded_leg(&self) -> Result<()> {
        let (position, admission) = (Uuid::now_v7(), Uuid::now_v7());
        let at = |day: u32| Utc.with_ymd_and_hms(2026, 12, day, 12, 0, 0).unwrap();
        let scope = &self.accounting.account_scope;
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO balance_leg_admissions (entry_intent_id,position_id,tenant_id,venue_id,account_scope,symbol,decided_month,taker_bps,gap_bps,notional_margin_bps,min_notional,lot_step,fee_asset_policy,envelope_source,envelope_as_of,envelope_hash,planned_qty,requested_qty,reference_price,remainder_reserve,admission_charge,initial_trigger,created_at)
            VALUES ($1,$2,$3,$4,$5,$6,'2026-12-01',10,10,200,5,0.00001,'base','fixture rules',$7,'fixture-hash',10,10,100,0.5,6.7521,90,$7)")
            .bind(admission).bind(position).bind(self.tenant).bind(SPOT).bind(scope).bind(SYMBOL).bind(at(1))
            .execute(&mut *tx).await?;
        sqlx::query("INSERT INTO balance_legs (position_id,tenant_id,venue_id,account_scope,symbol,admission_intent_id,decided_month,cohort_month,target_trigger,gross_qty,acquisition_cost,base_commission,base_commission_final,executable_qty,consumed_cum,created_at)
            VALUES ($1,$2,$3,$4,$5,$6,'2026-12-01','2026-12-01',90,10,1000,0.1,true,9,2,$7)")
            .bind(position).bind(self.tenant).bind(SPOT).bind(scope).bind(SYMBOL).bind(admission).bind(at(1))
            .execute(&mut *tx).await?;
        for (intent, kind, side, qty, price, fee, asset, day) in [
            (admission, "entry", "BUY", dec!(10), dec!(100), dec!(0.1), "BTC", 2),
            (Uuid::now_v7(), "sell", "SELL", dec!(2), dec!(120), dec!(1), "USDT", 5),
        ] {
            let id = TRADES.fetch_add(1, std::sync::atomic::Ordering::Relaxed).to_string();
            sqlx::query("INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,last_client_order_id,owner,intent_id,position_id,kind,side,order_type,orig_qty,status,phase,executed_cum,fills_qty,last_checked_at,venue_time_ms,venue_update_time_ms,venue_transact_time_ms,venue_working_time_ms,live_seen_at,terminal_seen_at)
                VALUES ($1,$2,$3,$4,$5,$4,$4,'leg',$6,$7,$8,$9,'LIMIT',$10,'FILLED','terminal',$10,$10,$11,0,0,0,0,$11,$11)")
                .bind(SPOT).bind(scope).bind(SYMBOL).bind(&id).bind(self.tenant).bind(intent).bind(position)
                .bind(kind).bind(side).bind(qty).bind(at(day))
                .execute(&mut *tx).await?;
            sqlx::query(
                "INSERT INTO order_fills VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$12)",
            )
            .bind(SPOT)
            .bind(scope)
            .bind(SYMBOL)
            .bind(format!("{id}0"))
            .bind(&id)
            .bind(self.tenant)
            .bind(price)
            .bind(qty)
            .bind(qty * price)
            .bind(fee)
            .bind(asset)
            .bind(at(day))
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query("UPDATE accounting_state SET version = version + 1 WHERE tenant_id = $1")
            .bind(self.tenant)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// `script`'s statements (separated by "; ") on `tenant`, triggers off.
    pub(crate) async fn script(&self, script: &str, tenant: Uuid) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await?;
        for statement in script.split("; ") {
            let query = sqlx::query(statement);
            let query = if statement.contains("$1") {
                query.bind(tenant)
            } else {
                query
            };
            query.execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn version(&self) -> Result<i64> {
        Ok(sqlx::query_scalar("SELECT version FROM accounting_state WHERE tenant_id = $1")
            .bind(self.tenant)
            .fetch_one(&self.pool)
            .await?)
    }

    /// A monthly_state write as its writers make it: the row and every
    /// version row of the tenant in one transaction (v16:1180).
    async fn set_capital(&self, capital: Decimal) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE monthly_state SET capital_base = $1 WHERE (year, month) = (2026, 12)")
            .bind(capital)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE accounting_state SET version = version + 1 WHERE tenant_id = $1")
            .bind(self.tenant)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// An entry intent of this venue with no `venue_orders` row.
    async fn unrowed_intent(&self, position: Uuid, not_sent: bool) -> Result<Uuid> {
        let intent = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO order_intents (intent_id, tenant_id, venue_id, account_scope, client_order_id, \
             position_id, kind, params, not_sent, created_at) \
             VALUES ($1, $2, $3, $4, $5, $6, 'entry', '{}', $7, $8)",
        )
        .bind(intent)
        .bind(self.tenant)
        .bind(SPOT)
        .bind(&self.accounting.account_scope)
        .bind(format!("rb-{intent}"))
        .bind(position)
        .bind(not_sent)
        .bind(Utc.with_ymd_and_hms(2026, 12, 18, 12, 0, 0).unwrap())
        .execute(&self.pool)
        .await?;
        Ok(intent)
    }

    /// An open leg of cohort December with no order: its admission's
    /// intent is `intent` (the leg rows only; triggers off, as fixtures).
    pub(crate) async fn unsent_leg(&self, position: Uuid, intent: Uuid) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await?;
        insert_leg(&mut tx, self, position, intent).await?;
        tx.commit().await?;
        Ok(())
    }

    /// `statement` on `intent`, triggers off (a fixture's direct write).
    pub(crate) async fn raw(&self, statement: &str, intent: Uuid) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await?;
        sqlx::query(statement).bind(intent).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// The valuation statement's own `never_executed` for each open leg.
    async fn never_executed(&self) -> Result<Vec<bool>> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            .execute(&mut *tx)
            .await?;
        let row = sqlx::query(VALUATION_FACTS)
            .bind(self.tenant)
            .bind(SPOT)
            .fetch_one(&mut *tx)
            .await?;
        let legs: Value = row.try_get("legs")?;
        tx.rollback().await?;
        Ok(legs
            .as_array()
            .map(|legs| legs.iter().map(|l| l["never_executed"] == true).collect())
            .unwrap_or_default())
    }
}

/// A live order of `position`'s leg with intent `$1` (bound by `raw`).
fn leg_order(position: Uuid, id: &str, kind: &str, side: &str, phase: &str) -> String {
    format!(
        "INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,\
         last_client_order_id,owner,intent_id,position_id,kind,side,order_type,orig_qty,stop_price,status,phase,\
         executed_cum,fills_qty,last_checked_at,live_seen_at) \
         SELECT l.venue_id, l.account_scope, l.symbol, '{id}', l.tenant_id, '{id}', '{id}', 'leg', $1, \
         l.position_id, '{kind}', '{side}', 'LIMIT', 1, {stop}, 'NEW', '{phase}', 0, 0, now(), now() \
         FROM balance_legs l WHERE l.position_id = '{position}'",
        stop = if kind == "stop" { "60000" } else { "NULL" },
    )
}

/// The leg rows of an open December leg with no order (triggers off).
async fn insert_leg(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    rig: &Rig,
    position: Uuid,
    intent: Uuid,
) -> Result<()> {
    let created = Utc.with_ymd_and_hms(2026, 12, 18, 12, 0, 0).unwrap();
    sqlx::query("INSERT INTO balance_leg_admissions (entry_intent_id,position_id,tenant_id,venue_id,account_scope,symbol,decided_month,taker_bps,gap_bps,notional_margin_bps,min_notional,lot_step,fee_asset_policy,envelope_source,envelope_as_of,envelope_hash,planned_qty,requested_qty,reference_price,remainder_reserve,admission_charge,initial_trigger,created_at)
        VALUES ($1,$2,$3,$4,$5,$6,'2026-12-01',10,10,200,5,0.00001,'base','fixture rules',$7,'fixture-hash',0.0001,0.00011,73284.01,0.00008,6.7521,65955.60,$7)")
        .bind(intent).bind(position).bind(rig.tenant).bind(SPOT).bind(&rig.accounting.account_scope).bind(SYMBOL).bind(created)
        .execute(&mut **tx).await?;
    sqlx::query("INSERT INTO balance_legs (position_id,tenant_id,venue_id,account_scope,symbol,admission_intent_id,decided_month,target_trigger,consumed_cum,created_at)
        VALUES ($1,$2,$3,$4,$5,$6,'2026-12-01',65955.60,0,$7)")
        .bind(position).bind(rig.tenant).bind(SPOT).bind(&rig.accounting.account_scope).bind(SYMBOL).bind(intent).bind(created)
        .execute(&mut **tx).await?;
    Ok(())
}

/// The figures a snapshot reports, for coherence checks.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Figures {
    effective_basis: Option<Decimal>,
    realized_net: Option<Decimal>,
    latent: Option<Decimal>,
    unrealized: Option<Decimal>,
    marked_inventory: Option<Decimal>,
    legs: usize,
}

impl Figures {
    fn of(snapshot: &BalanceSnapshot) -> Self {
        Self {
            effective_basis: snapshot.effective_basis,
            realized_net: snapshot.realized_net,
            latent: snapshot.latent,
            unrealized: snapshot.unrealized,
            marked_inventory: snapshot.marked_inventory,
            legs: snapshot.legs.len(),
        }
    }
}

/// DESIGN-r6 §6 test 1: the certified month read whole is valid, and its
/// figures are the ledger's.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_certified_month_reads_valid_and_whole(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let generation = rig.journal.gate().invalidity_marks().generation;
    let snapshot = rig.snapshot().await?;
    ensure!(snapshot.valid(), "{snapshot:?}");
    ensure!(snapshot.month == december() && snapshot.version == rig.version().await?);
    ensure!(snapshot.generation == generation);
    ensure!(
        snapshot.effective_basis == Some(dec!(1805)) && snapshot.halt_basis == Some(dec!(1805))
    );
    ensure!(!snapshot.correction_closed && !snapshot.withdrawal_fence);
    ensure!(snapshot.realized_net == Some(Decimal::ZERO) && snapshot.latent == Some(Decimal::ZERO));
    ensure!(snapshot.legs.is_empty() && snapshot.expected_now == Some(dec!(1805)));
    ensure!(snapshot.source.uid.as_deref() == Some("4242"), "{:?}", snapshot.source);
    ensure!(snapshot.source.scope == rig.accounting.account_scope);
    Ok(())
}

/// 8l-7a's conditional bump, verbatim (the post-cutoff admission's CAS).
const ACCOUNTING_BUMP: &str = "UPDATE accounting_state SET version = version + 1 WHERE tenant_id = $1 AND venue_id = $2 AND ($3::BIGINT IS NULL OR version = $3) RETURNING version";

const INSIDE: [Step; 7] = [
    Step::AfterBounds,
    Step::AfterFacts,
    Step::AfterSettlement,
    Step::AfterCash,
    Step::AfterCohort,
    Step::AfterValuation,
    Step::AfterCommit,
];

/// DESIGN-r6 §6 test 2 (v16:1900): a writer that changes the book (a new
/// traded leg: realized net, unrealized, marked inventory, latent, legs)
/// committing after BOUNDS fixed the read's
/// snapshot leaves it `VersionMoved` alone with exactly the pre-write
/// figures of a cold read, never a mix (a figure read outside the
/// transaction would show the new latent); a capital write there shows no
/// `Basis` (FACTS′ inside the transaction). Before BOUNDS the write is read
/// whole, as a cold read after it. After the version re-read the snapshot
/// is valid at the old version, and the admission's conditional bump on it
/// is refused.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_writer_at_every_point_of_the_read(pool: PgPool) -> Result<()> {
    ensure!(include_str!("order_journal_balance.rs").contains(ACCOUNTING_BUMP));
    let rig = Rig::new(pool).await?;
    for step in INSIDE {
        let (before, version) = (rig.cold().await?, rig.version().await?);
        let snapshot = rig.snapshot_around(step, || rig.add_traded_leg()).await?;
        let after = rig.cold().await?;
        ensure!(snapshot.invalid == [SnapshotInvalid::VersionMoved], "{step:?}: {snapshot:?}");
        ensure!(Figures::of(&snapshot) == before, "{step:?}: {snapshot:?}");
        ensure!(
            after.realized_net != before.realized_net
                && after.unrealized != before.unrealized
                && after.marked_inventory != before.marked_inventory
                && after.latent != before.latent
                && after.legs != before.legs,
            "the writer moves every figure: {before:?} {after:?}"
        );
        ensure!(snapshot.version == version);

        let snapshot = rig.snapshot_around(step, || rig.set_capital(dec!(1700))).await?;
        ensure!(snapshot.invalid == [SnapshotInvalid::VersionMoved], "{step:?}: {snapshot:?}");
        rig.set_capital(dec!(1805)).await?;
    }

    let snapshot = rig.snapshot_around(Step::AfterBegin, || rig.add_traded_leg()).await?;
    let cold = rig.snapshot().await?;
    ensure!(Figures::of(&snapshot) == Figures::of(&cold), "before BOUNDS: {snapshot:?}");
    ensure!(snapshot.invalid == cold.invalid && snapshot.version == cold.version);

    let before = rig.cold().await?;
    let snapshot = rig.snapshot_around(Step::AfterVersion, || rig.add_traded_leg()).await?;
    ensure!(!snapshot.invalid.contains(&SnapshotInvalid::VersionMoved), "{snapshot:?}");
    ensure!(Figures::of(&snapshot) == before, "after the cutoff: {snapshot:?}");
    let bumped: Option<i64> = sqlx::query_scalar(ACCOUNTING_BUMP)
        .bind(rig.tenant)
        .bind(SPOT)
        .bind(snapshot.version)
        .fetch_optional(&rig.pool)
        .await?;
    ensure!(bumped.is_none(), "an entry decided on it is refused at the bump");
    Ok(())
}

/// DESIGN-r6 §6 test 9 (guardrails §1.2): 16 generated interleavings of a
/// book writer, a generation move and a gate-registered suspension at every
/// seam of the read. A database commit counts only between BOUNDS and the
/// version re-read, a memory move anywhere between steps 1 and 11, each
/// under its own reason; the figures are always one cold read's, before
/// the write or (before BOUNDS) after it; a valid snapshot saw neither.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn every_interleaving_respects_the_cutoffs(pool: PgPool) -> Result<()> {
    use proptest::{
        strategy::{Strategy as _, ValueTree as _},
        test_runner::TestRunner,
    };
    const SEAMS: [Step; 10] = [
        Step::AfterCapture,
        Step::AfterBegin,
        Step::AfterBounds,
        Step::AfterFacts,
        Step::AfterSettlement,
        Step::AfterCash,
        Step::AfterCohort,
        Step::AfterValuation,
        Step::AfterCommit,
        Step::AfterVersion,
    ];
    let rig = Rig::new(pool).await?;
    let mut runner = TestRunner::deterministic();
    let cases = (0..SEAMS.len(), 0u8..4);
    for _ in 0..16 {
        let (seam, action) = cases.new_tree(&mut runner).map_err(|e| anyhow!("{e}"))?.current();
        let key = format!("position:{}", Uuid::now_v7());
        let before = rig.cold().await?;
        let snapshot = rig
            .snapshot_around(SEAMS[seam], || async {
                match action {
                    1 => rig.add_traded_leg().await?,
                    2 => {
                        rig.journal.gate().record(IncidentReason::UncertainOutcome);
                    },
                    3 => {
                        ensure!(rig.streams.suspend(rig.journal.gate(), &key, None, "p").is_some())
                    },
                    _ => {},
                }
                Ok(())
            })
            .await?;
        rig.streams.clear(&key);
        let after = rig.cold().await?;
        let written_inside = action == 1 && (2..=8).contains(&seam);
        let written_before = action == 1 && seam < 2;
        let moved = action >= 2;
        let case = format!("seam {:?} action {action}: {snapshot:?}", SEAMS[seam]);
        ensure!(
            written_inside == snapshot.invalid.contains(&SnapshotInvalid::VersionMoved),
            "{case}"
        );
        ensure!(moved == snapshot.invalid.contains(&SnapshotInvalid::Moved), "{case}");
        ensure!(
            (action == 3) == snapshot.invalid.contains(&SnapshotInvalid::Suspended),
            "{case}"
        );
        let read_whole = if written_before { &after } else { &before };
        ensure!(Figures::of(&snapshot) == *read_whole, "{case}");
        if snapshot.valid() {
            ensure!(!written_inside && !moved, "{case}");
        }
    }
    Ok(())
}

/// DESIGN-r6 §6 test 5 in a later month: FACTS′'s revision, digest, reset
/// and correction path, through 8p-6's real first reset.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_later_month_reads_its_revision_and_reset(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    rig.complete_january().await?;
    let january = NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
    let at = Utc.with_ymd_and_hms(2027, 1, 1, 0, 5, 0).unwrap();
    let clock = move || at;
    let pre = rig.read_on(&rig.pool, at, &clock, None).await.map_err(|e| anyhow!("{e}"))?;
    ensure!(pre.invalid == [SnapshotInvalid::Month(Invalid::MissingReset)], "{pre:?}");
    let reset = crate::boundary::first_reset::first_reset(
        &rig.pool,
        &rig.accounting,
        &rig.streams,
        &rig.journal,
        january,
        at,
        ASSETS,
    )
    .await
    .map_err(|e| anyhow!("{e}"))?;
    ensure!(reset.applied(), "{reset:?}");
    let valid = rig.read_on(&rig.pool, at, &clock, None).await.map_err(|e| anyhow!("{e}"))?;
    ensure!(valid.valid() && valid.month == january, "{valid:?}");
    ensure!(valid.effective_basis == Some(dec!(1805)) && valid.halt_basis == Some(dec!(1805)));

    for (write, undo, expected) in [
        (
            "UPDATE boundary_snapshot_revisions SET d_fills = 1 WHERE tenant_id = $1",
            "UPDATE boundary_snapshot_revisions SET d_fills = 0 WHERE tenant_id = $1",
            vec![SnapshotInvalid::Month(Invalid::ChangedInputs)],
        ),
        (
            "UPDATE boundary_snapshots SET state = 'reopened' WHERE tenant_id = $1",
            "UPDATE boundary_snapshots SET state = 'complete' WHERE tenant_id = $1",
            vec![SnapshotInvalid::Month(Invalid::BoundaryPending)],
        ),
        (
            "UPDATE boundary_snapshots SET published_basis = 1700, corrected_at = now(), \
             closed_by_correction_at = now() WHERE tenant_id = $1",
            "UPDATE boundary_snapshots SET closed_by_correction_at = NULL, corrected_at = NULL, \
             published_basis = 1805 WHERE tenant_id = $1",
            vec![],
        ),
    ] {
        rig.raw(write, rig.tenant).await?;
        let read = rig.read_on(&rig.pool, at, &clock, None).await.map_err(|e| anyhow!("{e}"))?;
        ensure!(read.invalid == expected, "{write}: {read:?}");
        ensure!(read.correction_closed == write.contains("closed_by_correction"), "{read:?}");
        rig.raw(undo, rig.tenant).await?;
    }
    Ok(())
}

/// DESIGN-r6 §6 test 3, against the gate: a generation move alone between
/// the capture and the end check is `Moved` alone.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_generation_move_alone_is_moved(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let snapshot = rig
        .snapshot_around(Step::AfterCapture, || async {
            rig.journal.gate().record(IncidentReason::UncertainOutcome);
            Ok(())
        })
        .await?;
    ensure!(snapshot.invalid == [SnapshotInvalid::Moved], "{snapshot:?}");
    Ok(())
}

/// DESIGN-r6 §6 test 4 (D6) through the reader: (a) a suspension present at
/// the capture and cleared before the end check, with no move, is
/// `Suspended` alone (the capture's read alone catches it); (b) one
/// registered through the gate mid-read is `Moved` and `Suspended`; (d) one
/// restored at start stays `Suspended`; (e) a month suspension on record
/// only in the database is the month's `Suspended`.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn every_suspension_is_caught_by_the_reader(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let key = format!("position:{}", Uuid::now_v7());
    let restored = || {
        (key.clone(), Suspended {
            suspension_id: Uuid::now_v7(),
            stream: ManagedStream::parse(&key).unwrap(),
            repaired_through_seq: None,
        })
    };

    rig.streams.restore([restored()]);
    let initial_only = rig
        .snapshot_around(Step::AfterCapture, || async {
            rig.streams.clear(&key);
            Ok(())
        })
        .await?;
    ensure!(initial_only.invalid == [SnapshotInvalid::Suspended], "(a) {initial_only:?}");

    let mid_read = rig
        .snapshot_around(Step::AfterBounds, || async {
            ensure!(rig.streams.suspend(rig.journal.gate(), &key, None, "mid-read").is_some());
            Ok(())
        })
        .await?;
    ensure!(
        mid_read.invalid == [SnapshotInvalid::Suspended, SnapshotInvalid::Moved],
        "(b) {mid_read:?}"
    );
    rig.streams.clear(&key);

    rig.streams.restore([restored()]);
    let start = rig.snapshot().await?;
    ensure!(start.invalid == [SnapshotInvalid::Suspended], "(d) {start:?}");
    rig.streams.clear(&key);

    sqlx::query(
        "INSERT INTO stream_suspensions (suspension_id, tenant_id, stream_key, stream_kind, month, error, suspended_at) \
         VALUES ($1, $2, 'system:month_boundary:2026-12', 'system', '2026-12-01', 'fixture', now())",
    )
    .bind(Uuid::now_v7())
    .bind(rig.tenant)
    .execute(&rig.pool)
    .await?;
    let on_record = rig.snapshot().await?;
    ensure!(
        on_record.invalid == [SnapshotInvalid::Month(Invalid::Suspended)],
        "(e) {on_record:?}"
    );
    Ok(())
}

/// DESIGN-r6 §6 test 5: each reason alone, the rest valid.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn each_reason_stands_alone(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;

    sqlx::query("UPDATE accounting_state SET budget_model = 'hwm_v1', version = version + 1 WHERE tenant_id = $1")
        .bind(rig.tenant)
        .execute(&rig.pool)
        .await?;
    let model = rig.snapshot().await?;
    ensure!(model.invalid == [SnapshotInvalid::Month(Invalid::Model)], "{model:?}");
    sqlx::query("UPDATE accounting_state SET budget_model = 'net_from_start_non_expanding_v1', version = version + 1 WHERE tenant_id = $1")
        .bind(rig.tenant)
        .execute(&rig.pool)
        .await?;

    sqlx::query(
        "UPDATE monthly_state SET monthly_budget_model = 'hwm_v1' WHERE (year, month) = (2026, 12)",
    )
    .execute(&rig.pool)
    .await?;
    let model = rig.snapshot().await?;
    ensure!(model.invalid == [SnapshotInvalid::Month(Invalid::Model)], "{model:?}");
    sqlx::query("UPDATE monthly_state SET monthly_budget_model = 'net_from_start_non_expanding_v1' WHERE (year, month) = (2026, 12)")
        .execute(&rig.pool)
        .await?;

    let straddle = rig.snapshot_with(&january_clock, None).await.map_err(|e| anyhow!("{e}"))?;
    ensure!(straddle.invalid == [SnapshotInvalid::MonthChanged], "{straddle:?}");

    let duplicated = [(SYMBOL, dec!(80000)), (SYMBOL, dec!(80001))];
    let refused = read(&rig.pool, &rig.accounting, &rig.streams, &rig.journal, &SnapshotInputs {
        now: now(),
        assets: ASSETS,
        marks: &duplicated,
        clock: &december_clock,
        seam: None,
    })
    .await
    .map_err(|e| anyhow!("{e}"))?;
    ensure!(
        matches!(refused.invalid.as_slice(), [SnapshotInvalid::Valuation(_)])
            && refused.latent.is_none(),
        "a refused valuation: {refused:?}"
    );
    Ok(())
}

/// DESIGN-r6 §6 test 7 (D2′): a carried leg of the month at any revision,
/// open or closed, makes the snapshot `Carried` (alone); without it the
/// month is valid.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_carried_leg_closes_the_month(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    ensure!(rig.snapshot().await?.valid());
    let mut tx = rig.pool.begin().await?;
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO boundary_carried_legs (tenant_id, venue_id, month, revision, position_id, account_scope, \
         symbol, cohort_month, kind, g_b, protected_at_b, exclusions, gap_bps, fee_bps, reserve_qty, \
         admission_charge, floor_quote, mark_value, downside) \
         VALUES ($1, $2, '2026-12-01', 1, $3, $4, $5, '2026-11-01', 'inventory', 0.0001, false, '[]', 10, 10, \
         0, 6.7521, 0, 8, 8)",
    )
    .bind(rig.tenant)
    .bind(SPOT)
    .bind(Uuid::now_v7())
    .bind(&rig.accounting.account_scope)
    .bind(SYMBOL)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let carried = rig.snapshot().await?;
    ensure!(carried.invalid == [SnapshotInvalid::Carried], "{carried:?}");
    Ok(())
}

/// DESIGN-r6 §6 test 7: an open leg of an earlier cohort with no carried row
/// (its latent is the carried excess's, which no reader gives yet) is
/// `CarriedOpen`, alone.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn an_earlier_cohort_open_leg_is_carried_open(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let position = Uuid::now_v7();
    rig.unsent_leg(position, Uuid::now_v7()).await?;
    // Decided and handed off in November: cohort_month = decided_month.
    for statement in [
        "UPDATE balance_leg_admissions SET decided_month = '2026-11-01' WHERE position_id = $1",
        "UPDATE balance_legs SET decided_month = '2026-11-01', cohort_month = '2026-11-01' \
         WHERE position_id = $1",
    ] {
        rig.raw(statement, position).await?;
    }
    let snapshot = rig.snapshot().await?;
    ensure!(snapshot.invalid == [SnapshotInvalid::CarriedOpen], "{snapshot:?}");
    ensure!(snapshot.legs.first().is_some_and(|leg| leg.latent.is_none()), "{snapshot:?}");
    Ok(())
}

/// DESIGN-r6 §6 test 6 (D3′) at the barrier: only the named unrowed intent
/// is excluded; another intent of the same leg, an id naming nothing and an
/// empty set (a restart) exclude nothing.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_exclusion_is_by_identity(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let position = Uuid::now_v7();
    rig.unsent_leg(position, Uuid::now_v7()).await?;
    let first = rig.unrowed_intent(position, false).await?;
    let query = SettlementQuery {
        tenant_id: rig.tenant,
        venue: &rig.accounting.venue,
        month: december(),
        now: now(),
        assets: ASSETS,
    };
    let barrier = |ids: Vec<Uuid>| {
        let (pool, query) = (rig.pool.clone(), query);
        async move {
            let mut tx = pool.begin().await?;
            let read = read_settlement_excluding(&mut tx, &query, &ids).await;
            tx.rollback().await?;
            anyhow::Ok(read.map_err(|e| anyhow!("{e}"))?)
        }
    };
    ensure!(barrier(vec![first]).await?.settled(), "the one proven-unsent intent");
    ensure!(!barrier(vec![]).await?.settled(), "a restart passes none");
    ensure!(!barrier(vec![Uuid::now_v7()]).await?.settled(), "an id naming nothing");
    let second = rig.unrowed_intent(position, false).await?;
    ensure!(!barrier(vec![first]).await?.settled(), "two on one leg: the other stays");
    ensure!(!barrier(vec![second]).await?.settled());
    ensure!(barrier(vec![first, second]).await?.settled());
    // A rowed order is never excluded: its intent in the set, its unknown
    // order still makes the leg unsettled.
    let third = rig.unrowed_intent(position, false).await?;
    rig.raw(&leg_order(position, "88001", "entry", "BUY", "unknown"), third).await?;
    ensure!(!barrier(vec![first, second, third]).await?.settled(), "a rowed order");
    let mut tx = rig.pool.begin().await?;
    let shared = read_settlement(&mut tx, &query).await.map_err(|e| anyhow!("{e}"))?;
    tx.rollback().await?;
    ensure!(!shared.settled(), "the shared barrier excludes nothing");
    Ok(())
}

/// DESIGN-r6 §6 test 11 (§2.4): a durably proven-unsent admission makes its
/// leg hold nothing in the snapshot; its `not_sent` not landed keeps the
/// charge; an outcome, uncertainty, disposition or a handed-off cohort each
/// makes the valuation statement's own `never_executed` false.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_durably_unsent_admission_holds_nothing(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let position = Uuid::now_v7();
    let intent = rig.unrowed_intent(position, true).await?;
    rig.unsent_leg(position, intent).await?;
    ensure!(rig.never_executed().await? == [true]);
    let snapshot = rig.snapshot().await?;
    ensure!(snapshot.valid(), "{snapshot:?}");
    let [leg] = snapshot.legs.as_slice() else {
        return Err(anyhow!("one leg: {snapshot:?}"));
    };
    ensure!(
        leg.holds_nothing && !leg.in_flight && leg.latent == Some(Decimal::ZERO),
        "{leg:?}"
    );

    for (clause, undo) in [
        (
            "UPDATE order_intents SET venue_outcome = 'success' WHERE intent_id = $1",
            "UPDATE order_intents SET venue_outcome = NULL WHERE intent_id = $1",
        ),
        (
            "UPDATE order_intents SET uncertain_at = now() WHERE intent_id = $1",
            "UPDATE order_intents SET uncertain_at = NULL WHERE intent_id = $1",
        ),
        (
            "UPDATE order_intents SET not_sent = false WHERE intent_id = $1",
            "UPDATE order_intents SET not_sent = true WHERE intent_id = $1",
        ),
        (
            "UPDATE balance_legs SET cohort_month = '2026-12-01' WHERE admission_intent_id = $1",
            "UPDATE balance_legs SET cohort_month = NULL WHERE admission_intent_id = $1",
        ),
        (
            "UPDATE balance_legs SET gross_qty = 0.0001, acquisition_cost = 7, base_commission = 0, \
             executable_qty = 0.0001 WHERE admission_intent_id = $1",
            "UPDATE balance_legs SET gross_qty = NULL, acquisition_cost = NULL, base_commission = NULL, \
             executable_qty = NULL WHERE admission_intent_id = $1",
        ),
        (
            "UPDATE balance_legs SET consumed_cum = 0.00001 WHERE admission_intent_id = $1",
            "UPDATE balance_legs SET consumed_cum = 0 WHERE admission_intent_id = $1",
        ),
        (
            "UPDATE order_intents SET disposition_kind = 'terminal_evidence', \
             disposition_treatment = 'unbooked_accepted', disposition_evidence = \
             '{\"order_ref\": \"x\", \"terminal_status\": \"CANCELED\", \"venue_record\": {\"x\": 1}}' \
             WHERE intent_id = $1",
            "UPDATE order_intents SET disposition_kind = NULL, disposition_treatment = NULL, \
             disposition_evidence = NULL WHERE intent_id = $1",
        ),
        (
            "UPDATE order_intents SET kind = 'exit' WHERE intent_id = $1",
            "UPDATE order_intents SET kind = 'entry' WHERE intent_id = $1",
        ),
        (
            "UPDATE order_intents SET position_id = gen_random_uuid() WHERE intent_id = $1",
            "UPDATE order_intents i SET position_id = l.position_id FROM balance_legs l \
             WHERE l.admission_intent_id = $1 AND i.intent_id = $1",
        ),
    ] {
        rig.raw(clause, intent).await?;
        ensure!(rig.never_executed().await? == [false], "{clause}");
        rig.raw(undo, intent).await?;
    }
    // Any order of the position, a stop here, is no proof of no-send.
    rig.raw(&leg_order(position, "77001", "stop", "SELL", "live"), Uuid::now_v7())
        .await?;
    ensure!(rig.never_executed().await? == [false], "an order of the position");
    rig.raw(
        "DELETE FROM venue_orders WHERE exchange_order_id = '77001' AND $1::uuid IS NOT NULL",
        intent,
    )
    .await?;
    ensure!(rig.never_executed().await? == [true]);

    // EntryUnknown is outside the SQL predicate: the statement still says
    // never executed, and the valuation's rule keeps the in-flight charge.
    rig.raw(
        "UPDATE balance_legs SET recovery_state = 'entry_unknown' WHERE admission_intent_id = $1",
        intent,
    )
    .await?;
    ensure!(rig.never_executed().await? == [true]);
    let unknown = rig.snapshot().await?;
    let leg = unknown.legs.first().ok_or_else(|| anyhow!("one leg"))?;
    ensure!(
        !leg.holds_nothing && leg.in_flight && leg.latent == Some(dec!(6.7521)),
        "{leg:?}"
    );
    rig.raw(
        "UPDATE balance_legs SET recovery_state = NULL WHERE admission_intent_id = $1",
        intent,
    )
    .await?;

    rig.raw("UPDATE order_intents SET not_sent = false WHERE intent_id = $1", intent)
        .await?;
    let landing_withheld = rig.snapshot().await?;
    let charged = landing_withheld.legs.first().ok_or_else(|| anyhow!("one leg"))?;
    ensure!(
        !charged.holds_nothing && charged.in_flight && charged.latent == Some(dec!(6.7521)),
        "{charged:?}"
    );
    ensure!(
        landing_withheld.invalid == [SnapshotInvalid::Month(Invalid::Settlement)],
        "its unrowed intent stays unsettled: {landing_withheld:?}"
    );
    Ok(())
}

/// A pool through 8m's database proxy (as 8p-6's tests build it).
pub(crate) async fn through_proxy(pool: &PgPool) -> Result<(DbProxy, PgPool)> {
    let options = pool.connect_options();
    let host = (options.get_host(), options.get_port());
    let upstream = tokio::net::lookup_host(host)
        .await?
        .next()
        .ok_or_else(|| anyhow!("an address"))?;
    let proxy = DbProxy::start(upstream).await.map_err(|e| anyhow!("{e}"))?;
    let url = robson_testkit::daemon_process::database_url_through(
        &std::env::var("DATABASE_URL")?,
        proxy.addr(),
        options.get_database().ok_or_else(|| anyhow!("a test database"))?,
    )
    .map_err(|e| anyhow!("{e}"))?;
    let proxied = PgPoolOptions::new()
        .max_connections(2)
        .test_before_acquire(false)
        .connect(&url)
        .await?;
    Ok((proxy, proxied))
}

/// Waits until every connection of `pool` is idle (SQLx returns a finished
/// connection from a spawned task), so the next read reuses one and a
/// retirement shows as one connection fewer. The pool's size then.
pub(crate) async fn settled(pool: &PgPool) -> Result<u32> {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while pool.num_idle() != pool.size() as usize {
        ensure!(std::time::Instant::now() < deadline, "the pool did not settle");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    ensure!(pool.size() >= 1, "a connection to reuse");
    Ok(pool.size())
}

async fn open_transactions(pool: &PgPool) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() \
         AND state LIKE 'idle in transaction%' AND pid <> pg_backend_pid()",
    )
    .fetch_one(pool)
    .await?)
}

/// DESIGN-r6 §6 test 8 (§2.3): nine statements on the wire in order; no row
/// lock while a read is held; a blackholed statement ends the read at its
/// 2 s client deadline, a terminated backend ends it at once, and a dropped
/// read ends it too, each retiring its connection (never returned to the
/// pool) with no transaction left open on the server; 64 open legs read
/// whole under the bounds.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_read_is_bounded_on_the_wire(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool.clone()).await?;
    let (proxy, proxied) = through_proxy(&pool).await?;

    proxy.enable_exact_query_trace(64);
    let snapshot = rig
        .read_on(&proxied, now(), &december_clock, None)
        .await
        .map_err(|e| anyhow!("{e}"))?;
    let trace = proxy.query_trace();
    proxy.disable_query_trace();
    ensure!(snapshot.valid(), "{snapshot:?}");
    ensure!(trace.len() == 9, "{trace:#?}");
    ensure!(
        trace[0].starts_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY"),
        "{trace:#?}"
    );
    ensure!(trace[1] == BOUNDS && trace[2] == *SNAPSHOT_FACTS, "{trace:#?}");
    ensure!(trace[7] == "COMMIT" && trace[8] == VERSION, "{trace:#?}");

    let held = rig
        .around_on(&proxied, now(), &december_clock, Step::AfterValuation, || async {
            let locks: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks l JOIN pg_class c ON c.oid = l.relation \
                 WHERE c.relnamespace = 'public'::regnamespace \
                   AND l.mode IN ('RowShareLock', 'RowExclusiveLock', 'ShareUpdateExclusiveLock', \
                                  'ShareLock', 'ShareRowExclusiveLock', 'ExclusiveLock', 'AccessExclusiveLock') \
                   AND l.pid <> pg_backend_pid()",
            )
            .fetch_one(&pool)
            .await?;
            ensure!(locks == 0, "{locks} locks above AccessShare held by the read");
            Ok(())
        })
        .await?
        .map_err(|e| anyhow!("{e}"))?;
    ensure!(held.valid(), "{held:?}");

    // A blackhole inside the transaction: the server's 1 s idle bound ends
    // it before the client deadline. At VERSION (autocommit, no server bound)
    // only the 2 s client deadline can, and does.
    for (step, at_least, below) in [
        (Step::AfterFacts, Duration::ZERO, CLIENT_DEADLINE),
        (Step::AfterCommit, CLIENT_DEADLINE, CLIENT_DEADLINE + Duration::from_millis(900)),
    ] {
        let fresh = rig.read_on(&proxied, now(), &december_clock, None).await;
        ensure!(fresh.is_ok_and(|s| s.valid()), "the pool serves a fresh read");
        let size = settled(&proxied).await?;
        let started = std::time::Instant::now();
        let blackholed = rig
            .around_on(&proxied, now(), &december_clock, step, || async {
                proxy.set_mode(ProxyMode::Blackhole);
                Ok(())
            })
            .await?;
        let elapsed = started.elapsed();
        proxy.set_mode(ProxyMode::Pass);
        let error = blackholed.err().ok_or_else(|| anyhow!("{step:?}: the read answered"))?;
        ensure!(elapsed >= at_least && elapsed < below, "{step:?}: {elapsed:?} {error}");
        if step == Step::AfterCommit {
            ensure!(error.to_string().contains("client deadline"), "{error}");
        }
        ensure!(proxied.size() + 1 == size, "retired: {} of {size}", proxied.size());
    }

    // A statement error: the snapshot's backend terminated mid-read.
    let fresh = rig.read_on(&proxied, now(), &december_clock, None).await;
    ensure!(fresh.is_ok_and(|s| s.valid()), "the pool serves a fresh read");
    let size = settled(&proxied).await?;
    let terminated = rig
        .around_on(&proxied, now(), &december_clock, Step::AfterSettlement, || async {
            let killed: i64 = sqlx::query_scalar(
                "SELECT count(*) FILTER (WHERE pg_terminate_backend(pid)) FROM pg_stat_activity \
                 WHERE datname = current_database() AND state LIKE 'idle in transaction%' \
                   AND pid <> pg_backend_pid()",
            )
            .fetch_one(&pool)
            .await?;
            ensure!(killed == 1, "{killed} backends in a transaction");
            Ok(())
        })
        .await?;
    ensure!(terminated.is_err(), "{terminated:?}");
    ensure!(proxied.size() + 1 == size, "retired: {} of {size}", proxied.size());

    // A dropped read, held after BOUNDS.
    let fresh = rig.read_on(&proxied, now(), &december_clock, None).await;
    ensure!(fresh.is_ok_and(|s| s.valid()));
    let size = settled(&proxied).await?;
    let (seam, mut paused) = mpsc::unbounded_channel::<(Step, oneshot::Sender<()>)>();
    let mut reading = Box::pin(rig.read_on(&proxied, now(), &december_clock, Some(seam)));
    let held_at = loop {
        tokio::select! {
            done = &mut reading => return Err(anyhow!("the read ended unpaused: {done:?}")),
            Some((step, resume)) = paused.recv() => {
                if step == Step::AfterBounds {
                    break resume;
                }
                let _ = resume.send(());
            }
        }
    };
    ensure!(open_transactions(&pool).await? == 1);
    drop(reading);
    drop(held_at);
    ensure!(proxied.size() + 1 == size, "retired on drop: {} of {size}", proxied.size());
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while open_transactions(&pool).await? != 0 {
        ensure!(std::time::Instant::now() < deadline, "the server ended the dropped transaction");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // 64 open legs, the valuation's cap: read whole inside the bounds (each
    // statement under its 1 s server timeout, the whole under 2 s).
    for _ in 0..64 {
        rig.add_in_flight_leg().await?;
    }
    let started = std::time::Instant::now();
    let loaded = rig.snapshot().await?;
    let elapsed = started.elapsed();
    ensure!(loaded.legs.len() == 64 && elapsed < CLIENT_DEADLINE, "{elapsed:?}: {loaded:?}");
    ensure!(loaded.latent == Some(dec!(6.7521) * Decimal::from(64)), "{loaded:?}");
    println!("BALANCE_SNAPSHOT_BOUND legs=64 elapsed_ms={}", elapsed.as_millis());
    Ok(())
}

/// DESIGN-r6 §6 test 3 and 9 for the memory side (crash-points: pending
/// evidence binds only in the isolated composition until 8j-2): 16
/// generated cases of one memory transition at one seam, through the
/// reader. A pending rise mid-read is `Pending` and `Moved`; evidence
/// pending at the capture and acknowledged mid-read is `Pending` alone; a
/// registered suspension is `Suspended` and `Moved`; one present at the
/// capture and cleared mid-read is `Suspended` alone; a generation move is
/// `Moved` alone; a move after the end check leaves the read valid at a
/// generation the gate has left, which is what 8l-7b's authorization refuses
/// (`memory_invalidation_before_authorization_refuses`,
/// `interleaved_invalidators_never_precede_an_authorized_ticket`).
#[cfg(feature = "crash-points")]
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn every_memory_transition_through_the_reader(pool: PgPool) -> Result<()> {
    use proptest::{
        strategy::{Strategy as _, ValueTree as _},
        test_runner::TestRunner,
    };
    use robson_exec::{
        clock_records::RawClockCapture,
        gate::{EpochView, PendingExecutionEvidence, PendingExecutionRegistration},
        venue::{OrderPhase, VenueOrderRecord},
        venue_clock::ClockDomain,
    };
    const SEAMS: [Step; 10] = [
        Step::AfterCapture,
        Step::AfterBegin,
        Step::AfterBounds,
        Step::AfterFacts,
        Step::AfterSettlement,
        Step::AfterCash,
        Step::AfterCohort,
        Step::AfterValuation,
        Step::AfterCommit,
        Step::AfterVersion,
    ];
    let rig = Rig::new(pool).await?;
    let gate = Arc::clone(rig.journal.gate());
    gate.begin_epoch(EpochView { epoch_seq: 7, unclean_reason: None }, None, Vec::new());
    let epoch = Uuid::from_u128(0xe9);
    let domain = ClockDomain::new(Uuid::from_u128(0xb0), 0, 0).map_err(|e| anyhow!("{e:?}"))?;
    let owner = gate.bind_pending_execution(epoch).ok_or_else(|| anyhow!("the slot binds"))?;
    let second = std::sync::atomic::AtomicI64::new(100);
    let rise = || {
        let at = second.fetch_add(2, std::sync::atomic::Ordering::Relaxed);
        let capture = |s: i64| RawClockCapture {
            epoch,
            wall_seconds: s,
            wall_nanoseconds: 0,
            domain,
            before_ns: i128::from(s) * 1_000_000_000,
            after_ns: i128::from(s) * 1_000_000_000 + 1,
        };
        let evidence = PendingExecutionEvidence {
            sample: Uuid::from_u128(0x5a),
            send: capture(at),
            receive: capture(at + 1),
            executed: Decimal::from(at),
        };
        let record = VenueOrderRecord {
            exchange_order_id: "1".into(),
            client_order_id: "local".into(),
            orig_client_order_id: None,
            symbol: SYMBOL.into(),
            side: robson_domain::OrderSide::Sell,
            order_type: "MARKET".into(),
            protection_kind: None,
            status: "PARTIALLY_FILLED".into(),
            phase: OrderPhase::Live,
            orig_qty: Decimal::from(1_000_000),
            executed_qty: Decimal::from(at),
            cumulative_quote_qty: None,
            stop_price: None,
            expiry_reason: None,
            transact_time_ms: None,
            time_ms: None,
            update_time_ms: None,
            working_time_ms: None,
        };
        match owner.register(evidence, Arc::new(record)) {
            PendingExecutionRegistration::Issued(ticket) => Ok(ticket),
            _ => Err(anyhow!("the rise was not issued")),
        }
    };
    let key = format!("position:{}", Uuid::now_v7());
    let restored = || {
        (key.clone(), Suspended {
            suspension_id: Uuid::now_v7(),
            stream: ManagedStream::parse(&key).unwrap(),
            repaired_through_seq: None,
        })
    };
    let mut runner = TestRunner::deterministic();
    let cases = (0..SEAMS.len(), 0u8..6);
    for _ in 0..16 {
        let (seam, action) = cases.new_tree(&mut runner).map_err(|e| anyhow!("{e}"))?.current();
        let mut ticket = None;
        match action {
            3 => rig.streams.restore([restored()]),
            4 => ticket = Some(rise()?),
            _ => {},
        }
        let raised = std::sync::Mutex::new(None);
        let snapshot = rig
            .snapshot_around(SEAMS[seam], || async {
                match action {
                    0 => {
                        gate.record(IncidentReason::UncertainOutcome);
                    },
                    1 => ensure!(rig.streams.suspend(&gate, &key, None, "p").is_some()),
                    2 => *raised.lock().unwrap() = Some(rise()?),
                    3 => rig.streams.clear(&key),
                    4 => ensure!(owner.acknowledge(ticket.take().unwrap())),
                    _ => {},
                }
                Ok(())
            })
            .await?;
        if action == 5 {
            gate.record(IncidentReason::UncertainOutcome);
            ensure!(snapshot.valid(), "{snapshot:?}");
            ensure!(gate.invalidity_marks().generation != snapshot.generation);
            continue;
        }
        let expected = match action {
            0 => vec![SnapshotInvalid::Moved],
            1 => vec![SnapshotInvalid::Suspended, SnapshotInvalid::Moved],
            2 => vec![SnapshotInvalid::Pending, SnapshotInvalid::Moved],
            3 => vec![SnapshotInvalid::Suspended],
            _ => vec![SnapshotInvalid::Pending],
        };
        let case = format!("seam {:?} action {action}: {snapshot:?}", SEAMS[seam]);
        ensure!(snapshot.invalid == expected, "{case}");
        if let Some(raised) = raised.into_inner().unwrap() {
            ensure!(owner.acknowledge(raised), "{case}");
        }
        rig.streams.clear(&key);
        ensure!(rig.snapshot().await?.valid(), "clear again after {case}");
    }
    Ok(())
}

/// DESIGN-r6 §6 test 5, the cash and settlement half: each alone through
/// the composed reader. Zero basis; an uncertified activation; an
/// accounting invalidation; an open missing discrepancy; an impairment of
/// E(now) (a discovered fill inside the anchor's hull); and the withdrawal
/// fence, which is an admission refusal and no reason.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn each_cash_and_settlement_reason_stands_alone(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    let t = rig.tenant;
    let (sample, epoch) = (rig.sample, rig.epoch);
    let cases: Vec<(String, String, Vec<SnapshotInvalid>)> = vec![
        (
            "UPDATE activation_bases SET previous_basis = 0, basis = 0 WHERE tenant_id = $1; \
             UPDATE monthly_state SET capital_base = 0 WHERE (year, month) = (2026, 12)".into(),
            "UPDATE activation_bases SET previous_basis = 1805, basis = 1805 WHERE tenant_id = $1; \
             UPDATE monthly_state SET capital_base = 1805 WHERE (year, month) = (2026, 12)".into(),
            vec![SnapshotInvalid::Month(Invalid::Basis)],
        ),
        (
            "UPDATE activation_bases SET state = 'pending', certified_at = NULL, as_of = NULL \
             WHERE tenant_id = $1"
                .into(),
            "UPDATE activation_bases SET state = 'certified', certified_at = '2026-12-15T12:00:00Z', \
             as_of = '2026-12-15T12:00:00Z' WHERE tenant_id = $1"
                .into(),
            vec![SnapshotInvalid::Month(Invalid::Uncertified)],
        ),
        (
            format!(
                "INSERT INTO accounting_invalidations (invalidation_id, tenant_id, venue_id, month, reason, \
                 evidence_key, account_scope, symbol, exchange_order_id, trade_id, trade_time) VALUES \
                 ('{}', $1, '{SPOT}', '2026-12-01', 'unattributed_fill', 'k', 'x', '{SYMBOL}', '1', '1', \
                 '2026-12-10T00:00:00Z')",
                Uuid::now_v7()
            ),
            "DELETE FROM accounting_invalidations WHERE tenant_id = $1".into(),
            vec![SnapshotInvalid::Month(Invalid::Settlement)],
        ),
        (
            format!(
                "INSERT INTO cash_discrepancies (discrepancy_id,tenant_id,venue_id,direction,state,first_send_at,\
                 first_receive_at,first_u_ns,first_sample_id,first_epoch_id,first_interval_start,first_interval_end,\
                 first_delta,checkpoint_cut,checkpoint_interval_start,checkpoint_interval_end,opened_version,\
                 last_seen_at,min_delta) VALUES ('{d}',$1,'{SPOT}','missing','open','2026-12-18T00:00:00.15Z',\
                 '2026-12-18T00:00:00.35Z',150000000,'{sample}','{epoch}','2026-12-18T00:00:00Z',\
                 '2026-12-18T00:00:00.5Z',-100,'2026-12-15T12:00:00Z','2026-12-15T12:00:00Z',\
                 '2026-12-15T12:00:00.5Z',1,'2026-12-18T00:00:00.35Z',-100); \
                 INSERT INTO cash_sightings VALUES ('{d}',1,$1,'{SPOT}','2026-12-18T00:00:00.15Z',\
                 '2026-12-18T00:00:00.35Z',150000000,'{sample}','{epoch}','2026-12-18T00:00:00Z',\
                 '2026-12-18T00:00:00.5Z',-100)",
                d = Uuid::now_v7()
            ),
            "DELETE FROM cash_sightings WHERE tenant_id = $1; DELETE FROM cash_discrepancies WHERE tenant_id = $1"
                .into(),
            vec![SnapshotInvalid::Month(Invalid::Cash)],
        ),
        (
            format!(
                "INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,\
                 last_client_order_id,owner,side,order_type,orig_qty,status,phase,executed_cum,fills_qty,\
                 last_checked_at,live_seen_at,terminal_seen_at) VALUES ('{SPOT}','ctx',\
                 '{SYMBOL}','9001',$1,'9001','9001','discovered','BUY','MARKET',0.1,'FILLED','terminal',0.1,0.1,\
                 '2026-12-15T12:00:00Z','2026-12-15T12:00:00Z','2026-12-15T12:00:00Z'); \
                 INSERT INTO order_fills VALUES ('{SPOT}','ctx','{SYMBOL}','90010','9001',$1,100,0.1,10,0,'BTC',\
                 '2026-12-15T12:00:00Z','2026-12-15T12:00:00Z')"
            ),
            "DELETE FROM order_fills WHERE tenant_id = $1; DELETE FROM venue_orders WHERE tenant_id = $1".into(),
            vec![SnapshotInvalid::Month(Invalid::Cash)],
        ),
    ];
    for (write, undo, expected) in cases {
        rig.script(&write, t).await?;
        let read = rig.snapshot().await?;
        ensure!(read.invalid == expected, "{write}: {read:?}");
        rig.script(&undo, t).await?;
        ensure!(rig.snapshot().await?.valid(), "undone: {undo}");
    }

    rig.script(
        &format!(
            "INSERT INTO cash_attested_flows (tenant_id, venue_id, economic_date, flow_id, reanchor_id, direction, \
             amount, date_rule, attributed_month, reanchor_mode) VALUES ($1, '{SPOT}', '2026-12-18T00:00:00Z', \
             '{}', '{}', 'withdrawal', 100, 'checkpoint_cut', '2026-12-01', 'attested')",
            Uuid::now_v7(),
            Uuid::now_v7()
        ),
        t,
    )
    .await?;
    let fenced = rig.snapshot().await?;
    ensure!(fenced.valid() && fenced.withdrawal_fence, "{fenced:?}");
    ensure!(
        fenced.expected_now == Some(dec!(1705)),
        "E(now) carries the withdrawal: {fenced:?}"
    );
    ensure!(
        !fenced.invalid.iter().any(|r| matches!(
            r,
            SnapshotInvalid::Moved | SnapshotInvalid::VersionMoved | SnapshotInvalid::Pending
        )),
        "the fence is no reason of the read: {fenced:?}"
    );
    Ok(())
}

/// DESIGN-r6 §6 test 8 at PLAN-r4 §7.2's cardinality (8l-3a's shared
/// `bound_fixture`: 200 legs, 2,000 intents, 1,000 orders, 10,000 fills, 51
/// anchors, 50 re-anchors and their sightings, an open discrepancy of 500
/// sightings), plus 64 open legs of the read's cohort that traded in it:
/// the composed read is its nine statements, each under its 1 s server
/// timeout, the whole under the 2 s client deadline, with its financial
/// arithmetic done (the cohort net, the valuation at its cap).
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_composed_read_keeps_its_bound_at_plan_cardinality(pool: PgPool) -> Result<()> {
    use crate::venue_ledger_store::cash::pg_tests::{bound_fixture, Book as CashBook};
    let book = CashBook::new(&pool).await?;
    let counts = bound_fixture(&pool, &book).await?;
    let (t, scope) = (book.tenant, &book.scope);
    // The fixture's 100 open legs are closed with their dust rows (its
    // totals kept); 64 open legs of the November cohort then trade in
    // November (each as `add_traded_leg`: 10 bought at 100, 2 sold at 120,
    // 7 held), so the cohort net, the valuation at its open-leg cap and
    // E(now) all do their arithmetic.
    sqlx::raw_sql(&format!("
        BEGIN;
        SET LOCAL session_replication_role = replica;
        INSERT INTO dust_ledger (position_id,tenant_id,venue_id,account_scope,symbol,entry_dust,write_off,pooled,close_at,last_fill_at)
            SELECT position_id,tenant_id,venue_id,account_scope,symbol,0.099,0,0.099,'2026-10-20T00:00:00Z','2026-10-20T00:00:00Z'
            FROM balance_legs WHERE tenant_id = '{t}' AND closed_at IS NULL;
        UPDATE balance_legs SET consumed_cum = 0.9, closed_at = '2026-10-20T00:00:00Z' WHERE tenant_id = '{t}' AND closed_at IS NULL;
        CREATE TEMP TABLE h AS SELECT n, ('80000000-0000-0000-0000-'||lpad(n::text,12,'0'))::uuid AS p,
            ('90000000-0000-0000-0000-'||lpad(n::text,12,'0'))::uuid AS a, (3000000000 + n * 2)::text AS entry,
            (3000000001 + n * 2)::text AS sell FROM generate_series(1,64) n;
        INSERT INTO leg_routes SELECT p,'{t}'::uuid,'binance:spot','{scope}','2026-11-01T00:00:00Z' FROM h;
        INSERT INTO balance_leg_admissions (entry_intent_id,position_id,tenant_id,venue_id,account_scope,symbol,decided_month,taker_bps,gap_bps,notional_margin_bps,min_notional,lot_step,fee_asset_policy,envelope_source,envelope_as_of,envelope_hash,planned_qty,requested_qty,reference_price,remainder_reserve,admission_charge,initial_trigger,created_at)
            SELECT a,p,'{t}'::uuid,'binance:spot','{scope}','{SYMBOL}','2026-11-01',10,10,200,5,0.00001,'base','fixture rules','2026-11-01T12:00:00Z','fixture-hash',10,10,100,0.5,6.7521,90,'2026-11-01T12:00:00Z' FROM h;
        INSERT INTO balance_legs (position_id,tenant_id,venue_id,account_scope,symbol,admission_intent_id,decided_month,cohort_month,target_trigger,gross_qty,acquisition_cost,base_commission,base_commission_final,executable_qty,consumed_cum,created_at)
            SELECT p,'{t}'::uuid,'binance:spot','{scope}','{SYMBOL}',a,'2026-11-01','2026-11-01',90,10,1000,0.1,true,9,2,'2026-11-01T12:00:00Z' FROM h;
        INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,last_client_order_id,owner,intent_id,position_id,kind,side,order_type,orig_qty,status,phase,executed_cum,fills_qty,last_checked_at,venue_time_ms,venue_update_time_ms,venue_transact_time_ms,venue_working_time_ms,live_seen_at,terminal_seen_at)
            SELECT 'binance:spot','{scope}','{SYMBOL}',entry,'{t}'::uuid,entry,entry,'leg',a,p,'entry','BUY','LIMIT',10,'FILLED','terminal',10,10,
                   '2026-11-02T12:00:00Z',0,0,0,0,'2026-11-02T12:00:00Z','2026-11-02T12:00:00Z' FROM h;
        INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,last_client_order_id,owner,intent_id,position_id,kind,side,order_type,orig_qty,status,phase,executed_cum,fills_qty,last_checked_at,venue_time_ms,venue_update_time_ms,venue_transact_time_ms,venue_working_time_ms,live_seen_at,terminal_seen_at)
            SELECT 'binance:spot','{scope}','{SYMBOL}',sell,'{t}'::uuid,sell,sell,'leg',gen_random_uuid(),p,'sell','SELL','LIMIT',2,'FILLED','terminal',2,2,
                   '2026-11-05T12:00:00Z',0,0,0,0,'2026-11-05T12:00:00Z','2026-11-05T12:00:00Z' FROM h;
        INSERT INTO order_fills
            SELECT 'binance:spot','{scope}','{SYMBOL}',entry||'0',entry,'{t}'::uuid,100,10,1000,0.1,'BTC','2026-11-02T12:00:00Z','2026-11-02T12:00:00Z' FROM h;
        INSERT INTO order_fills
            SELECT 'binance:spot','{scope}','{SYMBOL}',sell||'0',sell,'{t}'::uuid,120,2,240,1,'USDT','2026-11-05T12:00:00Z','2026-11-05T12:00:00Z' FROM h;
        COMMIT;
        ANALYZE balance_legs, balance_leg_admissions, dust_ledger, venue_orders, order_fills;
    ")).execute(&pool).await?;
    let accounting = BalanceAccounting::for_daemon(
        AccountKind::BalanceAccount,
        book.tenant,
        &VenueId::new(SPOT),
        &GenerationCell::default(),
    )
    .ok_or_else(|| anyhow!("a balance account"))?;
    let (proxy, proxied) = through_proxy(&pool).await?;
    let (streams, journal) = (EventStreams::default(), OrderJournal::unpersisted());
    let at = Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap();
    let clock = move || at;
    proxy.enable_exact_query_trace(64);
    let started = std::time::Instant::now();
    let snapshot = read(&proxied, &accounting, &streams, &journal, &SnapshotInputs {
        now: at,
        assets: ASSETS,
        marks: MARKS,
        clock: &clock,
        seam: None,
    })
    .await
    .map_err(|e| anyhow!("{e}"))?;
    let elapsed = started.elapsed();
    let trace = proxy.query_trace();
    ensure!(trace.len() == 9, "{trace:#?}");
    ensure!(elapsed < CLIENT_DEADLINE, "{elapsed:?}");
    // The arithmetic ran: 64 open legs at the cap, each holding 7 at the
    // 80,000 mark, a non-zero cohort net and a reserved latent.
    ensure!(snapshot.legs.len() == 64, "{snapshot:?}");
    ensure!(snapshot.marked_inventory == Some(dec!(35840000)), "{snapshot:?}");
    ensure!(snapshot.realized_net.is_some_and(|net| !net.is_zero()), "{snapshot:?}");
    ensure!(snapshot.latent.is_some_and(|latent| latent > Decimal::ZERO), "{snapshot:?}");
    ensure!(
        !snapshot
            .invalid
            .iter()
            .any(|r| matches!(r, SnapshotInvalid::Valuation(_) | SnapshotInvalid::CohortNet(_))),
        "{snapshot:?}"
    );
    println!(
        "BALANCE_SNAPSHOT_PLAN_BOUND counts={counts:?} elapsed_ms={} invalid={:?}",
        elapsed.as_millis(),
        snapshot.invalid
    );
    Ok(())
}

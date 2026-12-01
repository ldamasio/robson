//! 8l-6c proofs on PostgreSQL (8l PLAN-r4 §8 row 8l-6, split row 8l-6c): v16's
//! worked examples closed by the writer and read back by 8l-6b's reader to
//! the digit; the covered write-off's two conditions at their edges; the
//! transaction's statements, its one bump and generation advance, its
//! atomicity and its replay after a lost COMMIT answer; every refusal on
//! otherwise valid rows; and rows outside the leg's scope never read.
//! Fixture rows other writers own (the admission, the leg, its orders,
//! fills, intents and suspensions) are written under
//! `session_replication_role = replica`; every CHECK still holds. The writer
//! runs as in production, with every trigger and foreign key.
use std::{
    sync::atomic::{AtomicU64, Ordering as Counter},
    time::Instant,
};

use anyhow::{ensure, Result};
use chrono::{NaiveDate, TimeZone as _};
use proptest::{
    strategy::{Strategy, ValueTree},
    test_runner::{Config, RngSeed, TestRunner},
};
use robson_exec::venue::VenueId;
use robson_testkit::{
    daemon_process::database_url_through,
    db_proxy::{DbProxy, ProxyMode},
};
use rust_decimal_macros::dec;
use sqlx::{postgres::PgPoolOptions, Postgres, Transaction};

use super::*;
use crate::{
    balance_accounting::GenerationCell,
    spot_order_set_store::JournalGeneration,
    venue_ledger_store::{
        cash::pg_tests::{bound_fixture, Book as CashBook},
        trade_accounting::{read_cohort_net, CohortNetError, CohortNetQuery},
    },
};

const SYMBOL: &str = "BTCUSDT"; // A labelled fixture pair, never a policy restriction.
const ASSETS: CommissionAssets<'static> = CommissionAssets {
    symbol: SYMBOL,
    base: "BTC",
    quote: "USDT",
};
static IDS: AtomicU64 = AtomicU64::new(3_000_000);

fn next() -> String {
    IDS.fetch_add(1, Counter::Relaxed).to_string()
}

fn nov(day: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, day, 12, 0, 0).unwrap()
}

/// The close the tests request, finer than PostgreSQL keeps it.
fn requested_close() -> DateTime<Utc> {
    nov(6) + chrono::TimeDelta::nanoseconds(123_456_789)
}

/// That close as stored, written and replayed: its microseconds.
fn stored_close() -> DateTime<Utc> {
    nov(6) + chrono::TimeDelta::microseconds(123_456)
}

fn month() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 11, 1).unwrap()
}

#[derive(Clone)]
struct Trade {
    at: DateTime<Utc>,
    qty: Decimal,
    price: Decimal,
    fee: Decimal,
    asset: &'static str,
}

fn buy(qty: Decimal, price: Decimal, fee: Decimal) -> Trade {
    Trade {
        at: nov(2),
        qty,
        price,
        fee,
        asset: "BTC",
    }
}

fn sell(day: u32, qty: Decimal, price: Decimal, fee: Decimal) -> Trade {
    Trade {
        at: nov(day),
        qty,
        price,
        fee,
        asset: "USDT",
    }
}

#[derive(Clone)]
struct Order {
    kind: &'static str,
    trades: Vec<Trade>,
    /// Executed beyond the booked fills: incomplete when > 0.
    missing: Decimal,
    live: bool,
    /// An entry of a superseded admission, not the current one.
    stale: bool,
}

fn order(kind: &'static str, trades: Vec<Trade>) -> Order {
    Order {
        kind,
        trades,
        missing: Decimal::ZERO,
        live: false,
        stale: false,
    }
}

/// A leg as rows: its admission's terms, its partition and its orders.
#[derive(Clone)]
struct Leg {
    /// Q, C, B, final, X; `None` before the entry partition.
    partition: Option<(Decimal, Decimal, Decimal, bool, Decimal)>,
    consumed: Decimal,
    cohort: bool,
    recovery: Option<&'static str>,
    trigger: Decimal,
    gap_bps: Decimal,
    margin_bps: Decimal,
    min_notional: Decimal,
    charge: Decimal,
    orders: Vec<Order>,
}

const ENTRY: Decimal = dec!(73284.01);
const AF: Decimal = dec!(65889.6444);

/// v16 §3.7.2 example (a): protected, a partial stop at AF, then the
/// remainder R = 0.00007 written off inside the envelope (loss ≤ a 6.7521).
fn example_a() -> Leg {
    Leg {
        partition: Some((dec!(0.00011), dec!(8.0612411), dec!(0.00000011), true, dec!(0.0001))),
        consumed: dec!(0.00003),
        cohort: true,
        recovery: None,
        trigger: dec!(65955.60),
        gap_bps: dec!(10),
        margin_bps: dec!(200),
        min_notional: dec!(5),
        charge: dec!(6.7521),
        orders: vec![
            order("entry", vec![buy(dec!(0.00011), ENTRY, dec!(0.00000011))]),
            order("stop", vec![sell(5, dec!(0.00003), AF, dec!(0.0019767))]),
        ],
    }
}

/// v16 §3.7.2 example (c): not protectable, nothing sellable at mark 70,000;
/// R = G = X = 0.00007 written off, W = N (loss 5.8627208 ≤ a 6.6014).
fn example_c() -> Leg {
    Leg {
        partition: Some((dec!(0.00008), dec!(5.8627208), dec!(0.00000008), true, dec!(0.00007))),
        consumed: Decimal::ZERO,
        charge: dec!(6.6014),
        orders: vec![order("entry", vec![buy(
            dec!(0.00008),
            ENTRY,
            dec!(0.00000008),
        )])],
        ..example_a()
    }
}

/// Distinguishing control 1 sold out: Q 10, C 1000, B 0.1, X 9, all of X
/// sold; R = 0, W = D = 0.9.
fn sold_out() -> Leg {
    Leg {
        partition: Some((dec!(10), dec!(1000), dec!(0.1), true, dec!(9))),
        consumed: dec!(9),
        trigger: dec!(90),
        charge: dec!(200),
        orders: vec![
            order("entry", vec![buy(dec!(10), dec!(100), dec!(0.1))]),
            order("sell", vec![sell(5, dec!(2), dec!(120), dec!(1))]),
            order("stop", vec![sell(5, dec!(7), dec!(90), dec!(0.5))]),
        ],
        ..example_a()
    }
}

/// X = 0: N below one lot, no sell; W = D = N.
fn no_executable() -> Leg {
    Leg {
        partition: Some((dec!(0.00001), dec!(0.7328401), dec!(0.00000001), true, Decimal::ZERO)),
        consumed: Decimal::ZERO,
        orders: vec![order("entry", vec![buy(
            dec!(0.00001),
            ENTRY,
            dec!(0.00000001),
        )])],
        ..example_a()
    }
}

fn envelope(mark: Decimal) -> Option<Envelope> {
    Some(Envelope { mark, min_notional: dec!(5) })
}

/// One tenant's balance-account venue: its version row, a process epoch, a
/// clock sample, and the daemon's accounting context, opted or not.
#[derive(Clone)]
struct Rig {
    tenant: Uuid,
    scope: String,
    sample: Uuid,
    accounting: BalanceAccounting,
}

/// A durable close as stored, with the leg's own close time.
#[derive(Debug, PartialEq, Eq)]
struct Closed {
    row: DustRow,
    flags: (Option<bool>, Option<bool>),
    verdict: Option<String>,
    leg_closed_at: Option<DateTime<Utc>>,
}

impl Rig {
    async fn new(pool: &PgPool, opted: bool) -> Result<Self> {
        let (tenant, epoch, sample) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let scope = format!("dust-{tenant}");
        sqlx::query("INSERT INTO accounting_state (tenant_id,venue_id,budget_model) VALUES ($1,'binance:spot','net_from_start_non_expanding_v1')")
            .bind(tenant).execute(pool).await?;
        sqlx::query("INSERT INTO process_epochs (epoch_id,tenant_id,binary_version) VALUES ($1,$2,'8l-6c-fixture')")
            .bind(epoch).bind(tenant).execute(pool).await?;
        sqlx::query("INSERT INTO clock_samples (sample_id,tenant_id,venue_id,process_epoch,clock_domain,send_wall_seconds,send_wall_nanoseconds,send_tick_before,send_tick_after,receive_wall_seconds,receive_wall_nanoseconds,receive_tick_before,receive_tick_after,server_ms,theta2_ns,r_low_ns,r_high_ns,u2_ns,numeric_verdict,numeric_failures,algorithm_version,recorded_at) VALUES ($1,$2,'binance:spot',$3,ROW('boottime',$4::uuid,0,0)::budget_clock_domain_v38,1794614400,0,0,0,1794614400,0,0,0,0,-3589228800000000000,0,0,3589228800200000000,'invalid',1,1,now())")
            .bind(sample).bind(tenant).bind(epoch).bind(Uuid::now_v7())
            .execute(pool).await?;
        Self::with(pool, tenant, scope, sample, epoch, opted).await
    }

    /// The context of a balance daemon on rows that exist: the version row,
    /// the epoch and the clock sample.
    async fn with(
        pool: &PgPool,
        tenant: Uuid,
        scope: String,
        sample: Uuid,
        epoch: Uuid,
        opted: bool,
    ) -> Result<Self> {
        let cell = GenerationCell::default();
        if opted {
            let generation = JournalGeneration {
                tenant_id: tenant,
                account_scope: scope.clone(),
                generation_id: Uuid::now_v7(),
                process_epoch: epoch,
                source_audit_id: Uuid::now_v7(),
            };
            sqlx::query("INSERT INTO spot_order_set_generation (tenant_id,venue_id,account_scope,generation_id,process_epoch,source_audit_id,accounting_version,position_hints_complete) VALUES ($1,'binance:spot',$2,$3,$4,$5,0,true)")
                .bind(tenant).bind(&scope).bind(generation.generation_id)
                .bind(generation.process_epoch).bind(generation.source_audit_id)
                .execute(pool).await?;
            cell.publish(generation);
        }
        let accounting = BalanceAccounting {
            tenant_id: tenant,
            venue: VenueId::new(VenueId::BINANCE_SPOT),
            account_scope: scope.clone(),
            generation: cell,
        };
        Ok(Self { tenant, scope, sample, accounting })
    }

    fn writer<'a>(&'a self, pool: &'a PgPool) -> DustWriter<'a> {
        DustWriter { pool, accounting: &self.accounting }
    }

    fn request(&self, position_id: Uuid, envelope: Option<Envelope>) -> DustClose<'static> {
        DustClose {
            position_id,
            assets: ASSETS,
            close_at: requested_close(),
            clock: ClockEvidence {
                sample_id: self.sample,
                wall_delta_ms: 3,
                mono_delta_ms: 2,
                verdict: ClockVerdict::Valid,
            },
            envelope,
        }
    }

    async fn close(
        &self,
        pool: &PgPool,
        position: Uuid,
        envelope: Option<Envelope>,
    ) -> Result<DustClosed, DustRefusal> {
        self.writer(pool).close(&self.request(position, envelope)).await
    }

    async fn version(&self, pool: &PgPool) -> Result<i64> {
        Ok(sqlx::query_scalar("SELECT version FROM accounting_state WHERE tenant_id=$1")
            .bind(self.tenant)
            .fetch_one(pool)
            .await?)
    }

    async fn generation_version(&self, pool: &PgPool) -> Result<i64> {
        Ok(sqlx::query_scalar(
            "SELECT accounting_version FROM spot_order_set_generation WHERE tenant_id=$1",
        )
        .bind(self.tenant)
        .fetch_one(pool)
        .await?)
    }

    async fn stored(&self, pool: &PgPool, position: Uuid) -> Result<Option<Closed>> {
        let leg_closed_at: Option<DateTime<Utc>> =
            sqlx::query_scalar("SELECT closed_at FROM balance_legs WHERE position_id=$1")
                .bind(position)
                .fetch_one(pool)
                .await?;
        let row = sqlx::query_as::<_, (Decimal, Decimal, Decimal, DateTime<Utc>, DateTime<Utc>, Option<bool>, Option<bool>, Option<Decimal>, Option<Decimal>, Option<String>)>(
            "SELECT entry_dust,write_off,pooled,close_at,last_fill_at,loss_within_charge,unsellable_in_envelope,min_notional,write_off_price,close_clock_verdict FROM dust_ledger WHERE position_id=$1")
            .bind(position).fetch_optional(pool).await?;
        Ok(row.map(|r| Closed {
            row: DustRow {
                entry_dust: r.0,
                write_off: r.1,
                pooled: r.2,
                close_at: r.3,
                last_fill_at: r.4,
                covered: match (r.7, r.8) {
                    (Some(min_notional), Some(write_off_price)) => {
                        Some(Covered { min_notional, write_off_price })
                    },
                    _ => None,
                },
            },
            flags: (r.5, r.6),
            verdict: r.9,
            leg_closed_at,
        }))
    }

    /// Nothing written: the leg open, no dust row, the version as given.
    async fn untouched(&self, pool: &PgPool, position: Uuid, version: i64) -> Result<()> {
        let open: bool = sqlx::query_scalar(
            "SELECT closed_at IS NULL AND NOT EXISTS (SELECT 1 FROM dust_ledger WHERE position_id=$1) FROM balance_legs WHERE position_id=$1",
        )
        .bind(position)
        .fetch_one(pool)
        .await?;
        ensure!(open && self.version(pool).await? == version, "something was written");
        Ok(())
    }

    /// 8l-6b's reader on cohort M, as 8l-8 will run it.
    async fn net(&self, pool: &PgPool) -> Result<Decimal, CohortNetError> {
        let mut tx = pool.begin().await.map_err(backend)?;
        sqlx::raw_sql("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ; SET LOCAL lock_timeout = '300ms'; SET LOCAL statement_timeout = '1s'; SET LOCAL idle_in_transaction_session_timeout = '1s'")
            .execute(&mut *tx)
            .await
            .map_err(backend)?;
        let venue = VenueId::new(VenueId::BINANCE_SPOT);
        let query = CohortNetQuery {
            tenant_id: self.tenant,
            venue: &venue,
            month: month(),
            assets: &[ASSETS],
        };
        let net = read_cohort_net(&mut tx, &query).await;
        tx.rollback().await.map_err(backend)?;
        net
    }

    /// The leg's rows, under replica; its position id.
    async fn leg(&self, pool: &PgPool, leg: &Leg) -> Result<Uuid> {
        let mut tx = pool.begin().await?;
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await?;
        let position = self.leg_in(&mut tx, leg, &self.scope).await?;
        tx.commit().await?;
        Ok(position)
    }

    async fn leg_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        leg: &Leg,
        scope: &str,
    ) -> Result<Uuid> {
        let (position, admission) = (Uuid::now_v7(), Uuid::now_v7());
        sqlx::query("INSERT INTO leg_routes VALUES ($1,$2,'binance:spot',$3,$4)")
            .bind(position)
            .bind(self.tenant)
            .bind(scope)
            .bind(nov(1))
            .execute(&mut **tx)
            .await?;
        sqlx::query("INSERT INTO balance_leg_admissions (entry_intent_id,position_id,tenant_id,venue_id,account_scope,symbol,decided_month,taker_bps,gap_bps,notional_margin_bps,min_notional,lot_step,fee_asset_policy,envelope_source,envelope_as_of,envelope_hash,planned_qty,requested_qty,reference_price,remainder_reserve,admission_charge,initial_trigger,created_at)
            VALUES ($1,$2,$3,'binance:spot',$4,$5,'2026-11-01',10,$6,$7,$8,0.00001,'base','fixture rules',$9,'fixture-hash',1,1,100,0.1,$10,90,$9)")
            .bind(admission).bind(position).bind(self.tenant).bind(scope).bind(SYMBOL)
            .bind(leg.gap_bps).bind(leg.margin_bps).bind(leg.min_notional).bind(nov(1)).bind(leg.charge)
            .execute(&mut **tx).await?;
        let p = leg.partition;
        sqlx::query("INSERT INTO balance_legs (position_id,tenant_id,venue_id,account_scope,symbol,admission_intent_id,decided_month,cohort_month,target_trigger,gross_qty,acquisition_cost,base_commission,base_commission_final,executable_qty,consumed_cum,recovery_state,created_at)
            VALUES ($1,$2,'binance:spot',$3,$4,$5,'2026-11-01',$6,$7,$8,$9,$10,$11,$12,$13,$14,$15)")
            .bind(position).bind(self.tenant).bind(scope).bind(SYMBOL).bind(admission)
            .bind(leg.cohort.then(month)).bind(leg.trigger)
            .bind(p.map(|p| p.0)).bind(p.map(|p| p.1)).bind(p.map(|p| p.2))
            .bind(p.is_some_and(|p| p.3)).bind(p.map(|p| p.4)).bind(leg.consumed)
            .bind(leg.recovery).bind(nov(1))
            .execute(&mut **tx).await?;
        for order in &leg.orders {
            let current = order.kind == "entry" && !order.stale;
            let intent = if current { admission } else { Uuid::now_v7() };
            self.order(tx, scope, position, intent, order).await?;
        }
        Ok(position)
    }

    async fn order(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        scope: &str,
        position: Uuid,
        intent: Uuid,
        order: &Order,
    ) -> Result<String> {
        let id = next();
        let side = if order.kind == "entry" { "BUY" } else { "SELL" };
        let booked: Decimal = order.trades.iter().map(|t| t.qty).sum();
        let executed = booked + order.missing;
        sqlx::query("INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,last_client_order_id,owner,intent_id,position_id,kind,side,order_type,orig_qty,stop_price,status,phase,executed_cum,fills_qty,last_checked_at,live_seen_at,terminal_seen_at)
            VALUES ('binance:spot',$1,$2,$3,$4,$3,$3,'leg',$5,$6,$7,$8,'LIMIT',$9,CASE WHEN $7 = 'stop' THEN 90 END,$10,$11,$12,$13,$14,$14,$15)")
            .bind(scope).bind(SYMBOL).bind(&id).bind(self.tenant).bind(intent).bind(position)
            .bind(order.kind).bind(side).bind(executed.max(dec!(1)))
            .bind(if order.live { "NEW" } else { "FILLED" }).bind(if order.live { "live" } else { "terminal" })
            .bind(executed).bind(booked).bind(nov(1)).bind((!order.live).then(|| nov(1)))
            .execute(&mut **tx).await?;
        for trade in &order.trades {
            self.fill(tx, scope, &id, trade).await?;
        }
        Ok(id)
    }

    async fn fill(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        scope: &str,
        order: &str,
        trade: &Trade,
    ) -> Result<()> {
        sqlx::query("INSERT INTO order_fills VALUES ('binance:spot',$1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$11)")
            .bind(scope).bind(SYMBOL).bind(next()).bind(order).bind(self.tenant)
            .bind(trade.price).bind(trade.qty).bind(trade.qty * trade.price).bind(trade.fee)
            .bind(trade.asset).bind(trade.at)
            .execute(&mut **tx).await?;
        Ok(())
    }

    async fn raw(&self, pool: &PgPool, sql: &str) -> Result<()> {
        let mut tx = pool.begin().await?;
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await?;
        sqlx::raw_sql(sql).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
}

fn written(result: Result<DustClosed, DustRefusal>) -> Result<(DustRow, i64)> {
    match result {
        Ok(DustClosed::Written { row, version }) => Ok((row, version)),
        other => anyhow::bail!("not written: {other:?}"),
    }
}

/// W = D + R from the leg's own facts, with the covered write-off's evidence
/// and the request's valid close, read back by 8l-6b to v16's digits; a
/// sold-out and an X = 0 close store no write-off evidence.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn dust_row_pools_d_plus_r(pool: PgPool) -> Result<()> {
    let cases = [
        (
            example_a(),
            envelope(dec!(60000)),
            dec!(0.00000989),
            dec!(0.00007),
            Some(AF),
            nov(5),
            dec!(-6.086528468),
        ),
        (
            example_c(),
            envelope(dec!(70000)),
            dec!(0.00000992),
            dec!(0.00007),
            Some(dec!(70000)),
            nov(2),
            dec!(-5.8627208),
        ),
        (sold_out(), None, dec!(0.9), Decimal::ZERO, None, nov(5), dec!(-131.5)),
        (
            no_executable(),
            None,
            dec!(0.00000999),
            Decimal::ZERO,
            None,
            nov(2),
            dec!(-0.7328401),
        ),
    ];
    for (n, (leg, envelope, d, r, price, last, net)) in cases.into_iter().enumerate() {
        let rig = Rig::new(&pool, false).await?;
        let position = rig.leg(&pool, &leg).await?;
        let before = rig.version(&pool).await?;
        let (row, version) = written(rig.close(&pool, position, envelope).await)?;
        let expected = DustRow {
            entry_dust: d,
            write_off: r,
            pooled: d + r,
            close_at: stored_close(),
            last_fill_at: last,
            covered: price
                .map(|write_off_price| Covered { min_notional: dec!(5), write_off_price }),
        };
        ensure!(row == expected && version == before + 1, "{n}: {row:?} {version}");
        let stored = rig.stored(&pool, position).await?.expect("dust row");
        let flags = price.map(|_| true);
        ensure!(
            stored
                == Closed {
                    row: expected,
                    flags: (flags, flags),
                    verdict: Some("valid".into()),
                    leg_closed_at: Some(stored_close()),
                },
            "{n}: {stored:?}"
        );
        let read = rig.net(&pool).await;
        ensure!(read == Ok(net), "{n}: {read:?}");
    }
    Ok(())
}

/// v16 §3.7.4 (a): the loss including the write-off at most a. Example (a)'s
/// loss is 6.086528468: a = that writes, a = that − 10⁻⁹ refuses with nothing
/// written.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn uncovered_write_off_is_refused(pool: PgPool) -> Result<()> {
    for (charge, covered) in [(dec!(6.086528467), false), (dec!(6.086528468), true)] {
        let rig = Rig::new(&pool, false).await?;
        let position = rig.leg(&pool, &Leg { charge, ..example_a() }).await?;
        let before = rig.version(&pool).await?;
        let result = rig.close(&pool, position, envelope(dec!(60000))).await;
        match covered {
            true => {
                written(result)?;
            },
            false => {
                ensure!(matches!(result, Err(DustRefusal::LossAboveCharge)), "{result:?}");
                rig.untouched(&pool, position, before).await?;
            },
        }
    }
    // The fees count: without the stop's fee the loss, 6.084551768, would be
    // within a.
    let rig = Rig::new(&pool, false).await?;
    let leg = Leg { charge: dec!(6.0845518), ..example_a() };
    let position = rig.leg(&pool, &leg).await?;
    let result = rig.close(&pool, position, envelope(dec!(60000))).await;
    ensure!(matches!(result, Err(DustRefusal::LossAboveCharge)), "{result:?}");
    Ok(())
}

/// v16 §3.7.4 (b): the venue's minNotional unchanged, and R × max(mark, AF) ×
/// (1 − m) strictly below it. Example (a): R × AF × 0.98 = 4.52002960584.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn changed_min_notional_refuses_write_off(pool: PgPool) -> Result<()> {
    let edge = dec!(4.52002960584);
    let cases: [(Leg, Option<Envelope>, &str); 7] = [
        // The current filter is not the persisted one.
        (
            example_a(),
            Some(Envelope {
                mark: dec!(60000),
                min_notional: dec!(5.01),
            }),
            "MinNotionalChanged",
        ),
        // At the edge exactly: not strictly below, sellable.
        (
            Leg { min_notional: edge, ..example_a() },
            Some(Envelope { mark: dec!(60000), min_notional: edge }),
            "Sellable",
        ),
        // AF prices it, not a lower mark: 4.116 < 4.2 at the mark, 4.52 at AF.
        (
            Leg { min_notional: dec!(4.2), ..example_a() },
            Some(Envelope {
                mark: dec!(60000),
                min_notional: dec!(4.2),
            }),
            "Sellable",
        ),
        // A mark above AF prices it: 5.488 at 80,000.
        (example_a(), envelope(dec!(80000)), "Sellable"),
        (example_a(), None, "EnvelopeMissing"),
        // Just above the edge: written.
        (
            Leg {
                min_notional: dec!(4.52002960585),
                ..example_a()
            },
            Some(Envelope {
                mark: dec!(60000),
                min_notional: dec!(4.52002960585),
            }),
            "written",
        ),
        // Below AF, a mark just under 5 / (R × 0.98) is still unsellable.
        (example_a(), envelope(dec!(72886)), "written"),
    ];
    for (n, (leg, envelope, expected)) in cases.into_iter().enumerate() {
        let rig = Rig::new(&pool, false).await?;
        let position = rig.leg(&pool, &leg).await?;
        let before = rig.version(&pool).await?;
        let result = rig.close(&pool, position, envelope).await;
        let got = match &result {
            Ok(DustClosed::Written { .. }) => "written".to_string(),
            Ok(other) => format!("{other:?}"),
            Err(refusal) => format!("{refusal:?}"),
        };
        ensure!(got == expected, "{n}: {got}");
        if expected != "written" {
            rig.untouched(&pool, position, before).await?;
        }
    }
    Ok(())
}

async fn proxied(pool: &PgPool) -> Result<(DbProxy, PgPool)> {
    let options = pool.connect_options();
    let upstream = tokio::net::lookup_host((options.get_host(), options.get_port()))
        .await?
        .next()
        .expect("host");
    let proxy = DbProxy::start(upstream).await?;
    let url = database_url_through(
        &std::env::var("DATABASE_URL")?,
        proxy.addr(),
        options.get_database().expect("db"),
    )?;
    let proxied = PgPoolOptions::new()
        .max_connections(1)
        .test_before_acquire(false)
        .connect(&url)
        .await?;
    Ok((proxy, proxied))
}

/// Every statement the writer sends, by what it is.
fn shape(trace: &[String]) -> Vec<&'static str> {
    trace
        .iter()
        .map(|sql| match sql.trim() {
            sql if sql == CONTEXT.trim() => "context",
            sql if sql == WRITE.trim() => "write",
            "BEGIN" => "begin",
            "COMMIT" => "commit",
            "ROLLBACK" => "rollback",
            sql if sql == BOUNDS => "bounds",
            sql if sql == robson_eventlog::certificate::PARTICIPATE => "key",
            sql if sql == ACCOUNTING_ROWS => "lock",
            sql if sql.starts_with("WITH locked AS (") => "bump",
            sql if sql.contains("UPDATE public.spot_order_set_generation") => "cas",
            _ => "other",
        })
        .collect()
}

/// PLAN-r4 §6.5 and §7.2: the close is nine statements with an installed
/// generation and eight without; it moves the version once and advances the
/// generation once; a retry replays with no write and no bump; a failure
/// inside the write, a stale generation and a lost COMMIT answer leave
/// nothing partial; a durable close that is not this one conflicts.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn dust_close_is_atomic_idempotent_and_advances_generation_once(pool: PgPool) -> Result<()> {
    let (proxy, through) = proxied(&pool).await?;
    let head = ["begin", "bounds", "key", "lock", "context"];
    for opted in [true, false] {
        let rig = Rig::new(&pool, opted).await?;
        let position = rig.leg(&pool, &example_a()).await?;
        let before = rig.version(&pool).await?;
        proxy.enable_exact_query_trace(16);
        let (first, version) = written(rig.close(&through, position, envelope(dec!(60000))).await)?;
        let tail: &[&str] = match opted {
            true => &["bump", "cas", "write", "commit"],
            false => &["bump", "write", "commit"],
        };
        let trace = shape(&proxy.query_trace());
        ensure!(trace == [&head[..], tail].concat(), "{opted}: {trace:?}");
        ensure!(version == before + 1 && rig.version(&pool).await? == version, "one bump");
        if opted {
            ensure!(rig.generation_version(&pool).await? == version, "one generation advance");
        }
        // The retry: the stored close, nothing written, no bump.
        let stored = rig.stored(&pool, position).await?.expect("dust row");
        proxy.enable_exact_query_trace(16);
        let again = rig.close(&through, position, envelope(dec!(60000))).await;
        let trace = shape(&proxy.query_trace());
        ensure!(
            stored.row == first
                && matches!(&again, Ok(DustClosed::Replayed { row }) if *row == stored.row),
            "{again:?}"
        );
        ensure!(trace == [&head[..], &["rollback"]].concat(), "replay: {trace:?}");
        ensure!(rig.version(&pool).await? == version, "a replay never bumps");
    }

    // A failure inside the write statement (an unknown clock sample) leaves
    // the leg open, no row and the version unmoved.
    let rig = Rig::new(&pool, true).await?;
    let position = rig.leg(&pool, &example_a()).await?;
    let before = rig.version(&pool).await?;
    let mut request = rig.request(position, envelope(dec!(60000)));
    request.clock.sample_id = Uuid::now_v7();
    let result = rig.writer(&pool).close(&request).await;
    ensure!(matches!(result, Err(DustRefusal::Ledger(_))), "{result:?}");
    rig.untouched(&pool, position, before).await?;
    ensure!(rig.generation_version(&pool).await? == before, "no generation advance");

    // A stale generation: the CAS finds no row, nothing is written.
    rig.accounting.generation.publish(JournalGeneration {
        generation_id: Uuid::now_v7(),
        ..rig.accounting.generation.current().unwrap()
    });
    let result = rig.close(&pool, position, envelope(dec!(60000))).await;
    ensure!(
        matches!(result, Err(DustRefusal::Accounting(AccountingRefusal::StaleGeneration))),
        "{result:?}"
    );
    rig.untouched(&pool, position, before).await?;

    // A lost COMMIT answer: uncertain, then the retry replays the close.
    let rig = Rig::new(&pool, true).await?;
    let position = rig.leg(&pool, &example_a()).await?;
    proxy.set_mode(ProxyMode::DropCommitAckOf("INSERT INTO public.dust_ledger"));
    let lost = rig.close(&through, position, envelope(dec!(60000))).await;
    ensure!(matches!(lost, Err(DustRefusal::Ledger(LedgerError::Uncertain(_)))), "{lost:?}");
    let retried = rig.close(&through, position, envelope(dec!(60000))).await;
    ensure!(matches!(retried, Ok(DustClosed::Replayed { .. })), "{retried:?}");
    ensure!(rig.stored(&pool, position).await?.is_some(), "durable");

    // Durable closes that are not this one: another R, or this R with an
    // invalid verdict (8l-6b would refuse it forever).
    for (write_off, pooled, verdict, sample) in [
        ("0.00006", "0.00006989", "valid", true),
        ("0.00007", "0.00007989", "invalid", false),
    ] {
        let rig = Rig::new(&pool, false).await?;
        let position = rig.leg(&pool, &example_a()).await?;
        let sample = if sample {
            format!("'{}'", rig.sample)
        } else {
            "NULL".into()
        };
        rig.raw(&pool, &format!(
            "UPDATE balance_legs SET closed_at = '2026-11-06T12:00:00Z' WHERE position_id = '{position}';
             INSERT INTO dust_ledger (position_id,tenant_id,venue_id,account_scope,symbol,entry_dust,write_off,pooled,close_at,close_clock_sample_id,close_clock_wall_delta_ms,close_clock_mono_delta_ms,close_clock_verdict,last_fill_at,loss_within_charge,unsellable_in_envelope,min_notional,write_off_price)
             VALUES ('{position}','{}','binance:spot','{}','{SYMBOL}',0.00000989,{write_off},{pooled},'2026-11-06T12:00:00Z',{sample},0,0,'{verdict}','2026-11-05T12:00:00Z',true,true,5,65889.6444)",
            rig.tenant, rig.scope)).await?;
        let before = rig.version(&pool).await?;
        let result = rig.close(&pool, position, envelope(dec!(60000))).await;
        ensure!(matches!(result, Err(DustRefusal::Conflict)), "{verdict}: {result:?}");
        ensure!(rig.version(&pool).await? == before, "a conflict never bumps");
    }
    Ok(())
}

/// Each refusal of DESIGN-r2 §3 on example (a)'s rows changed in that one
/// fact: nothing stored, and the trace has no bump, CAS or write.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn close_refuses_unsettled_facts(pool: PgPool) -> Result<()> {
    let (proxy, through) = proxied(&pool).await?;
    let a = example_a();
    let with_stop = |stop: Order| Leg {
        orders: vec![a.orders[0].clone(), stop],
        ..a.clone()
    };
    let fill = &a.orders[1].trades[0];
    let entry = |trades: Vec<Trade>| order("entry", trades);
    let cases: Vec<(&str, Leg)> = vec![
        ("NoPartition", Leg {
            partition: None,
            consumed: Decimal::ZERO,
            ..a.clone()
        }),
        ("EmptyPartition", Leg {
            partition: a.partition.map(|p| (p.0, Decimal::ZERO, p.2, p.3, p.4)),
            ..a.clone()
        }),
        ("NoCohort", Leg { cohort: false, ..a.clone() }),
        ("ProvisionalFee", Leg {
            partition: a.partition.map(|p| (p.0, p.1, p.2, false, p.4)),
            ..a.clone()
        }),
        ("RecoveryState(\"cancel_uncertain\")", Leg {
            recovery: Some("cancel_uncertain"),
            ..a.clone()
        }),
        ("EntryNotSingle", Leg {
            orders: vec![
                Order { stale: true, ..a.orders[0].clone() },
                a.orders[1].clone(),
            ],
            ..a.clone()
        }),
        ("EntryUnfilled", Leg {
            orders: vec![entry(vec![]), a.orders[1].clone()],
            ..a.clone()
        }),
        ("OrderOpen", with_stop(Order { live: true, ..a.orders[1].clone() })),
        (
            "IncompleteFills",
            with_stop(Order {
                missing: dec!(0.00001),
                ..a.orders[1].clone()
            }),
        ),
        (
            "UnexpectedAsset",
            with_stop(order("stop", vec![Trade { asset: "BNB", ..fill.clone() }])),
        ),
        ("Deficit", Leg { consumed: dec!(0.00011), ..a.clone() }),
        ("SoldMismatch", Leg { consumed: dec!(0.00004), ..a.clone() }),
    ];
    let refused = |trace: Vec<&str>| !trace.iter().any(|s| matches!(*s, "bump" | "cas" | "write"));
    for (expected, leg) in cases {
        let rig = Rig::new(&pool, true).await?;
        let position = rig.leg(&pool, &leg).await?;
        let before = rig.version(&pool).await?;
        proxy.enable_exact_query_trace(16);
        let result = rig.close(&through, position, envelope(dec!(60000))).await;
        let trace = shape(&proxy.query_trace());
        ensure!(
            matches!(&result, Err(r) if format!("{r:?}") == expected),
            "{expected}: {result:?}"
        );
        ensure!(refused(trace.clone()), "{expected}: {trace:?}");
        rig.untouched(&pool, position, before).await?;
    }
    // A leg whose month's net could exceed a decimal (two sells of 1 at
    // 5e28), with an envelope that passes both covered predicates.
    let huge = dec!(50000000000000000000000000000);
    let unbounded = Leg {
        partition: Some((dec!(3), dec!(3), Decimal::ZERO, true, dec!(3))),
        consumed: dec!(2),
        trigger: dec!(1),
        min_notional: dec!(2),
        charge: dec!(1),
        orders: vec![
            entry(vec![buy(dec!(3), dec!(1), Decimal::ZERO)]),
            order("sell", vec![sell(5, dec!(1), huge, Decimal::ZERO)]),
            order("sell", vec![sell(5, dec!(1), huge, Decimal::ZERO)]),
        ],
        ..a.clone()
    };
    let rig = Rig::new(&pool, true).await?;
    let position = rig.leg(&pool, &unbounded).await?;
    let before = rig.version(&pool).await?;
    let result = rig
        .close(&pool, position, Some(Envelope { mark: dec!(1), min_notional: dec!(2) }))
        .await;
    ensure!(matches!(result, Err(DustRefusal::NetUnrepresentable)), "{result:?}");
    rig.untouched(&pool, position, before).await?;
    // An intent of the leg with no venue order, then an open suspension of
    // its stream, then an invalid clock; settled at last, it writes.
    let rig = Rig::new(&pool, true).await?;
    let position = rig.leg(&pool, &a).await?;
    let before = rig.version(&pool).await?;
    rig.raw(&pool, &format!(
        "INSERT INTO order_intents (intent_id,tenant_id,venue_id,account_scope,client_order_id,position_id,kind,params,created_at)
         VALUES (gen_random_uuid(),'{}','binance:spot','{}','x-1','{position}','exit','{{}}',now())",
        rig.tenant, rig.scope)).await?;
    let mut steps: Vec<(&str, String)> = vec![
        ("UnrowedIntent", format!("DELETE FROM order_intents WHERE position_id = '{position}';
            INSERT INTO stream_suspensions (suspension_id,tenant_id,stream_key,stream_kind,error,suspended_at)
            VALUES (gen_random_uuid(),'{}','position:{position}','position','e',now())", rig.tenant)),
        ("Suspended", format!("UPDATE stream_suspensions SET cleared_at = now() WHERE stream_key = 'position:{position}'")),
    ];
    for (expected, next) in steps.drain(..) {
        proxy.enable_exact_query_trace(16);
        let result = rig.close(&through, position, envelope(dec!(60000))).await;
        ensure!(
            matches!(&result, Err(r) if format!("{r:?}") == expected),
            "{expected}: {result:?}"
        );
        ensure!(refused(shape(&proxy.query_trace())), "{expected}");
        rig.raw(&pool, &next).await?;
    }
    let mut request = rig.request(position, envelope(dec!(60000)));
    request.clock.verdict = ClockVerdict::Invalid;
    proxy.enable_exact_query_trace(16);
    let result = rig.writer(&through).close(&request).await;
    ensure!(matches!(result, Err(DustRefusal::ClockInvalid)), "{result:?}");
    ensure!(refused(shape(&proxy.query_trace())), "ClockInvalid");
    rig.untouched(&pool, position, before).await?;
    written(rig.close(&pool, position, envelope(dec!(60000))).await)?;
    Ok(())
}

/// Rows outside the leg are never read. Requests in another tenant's, scope's
/// or symbol's context do not find the leg. Unauthored orders that share the
/// stop's exchange order id in another scope, another symbol and another venue
/// are live, carry an odd-asset fill and sell more; another tenant suspends
/// the same stream key. The close still writes example (a)'s exact row.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn close_reads_only_its_leg_scope(pool: PgPool) -> Result<()> {
    let rig = Rig::new(&pool, true).await?;
    let position = rig.leg(&pool, &example_a()).await?;
    // Only the tenant differs: same venue, scope and symbol.
    let other_tenant = Uuid::now_v7();
    sqlx::query("INSERT INTO accounting_state (tenant_id,venue_id,budget_model) VALUES ($1,'binance:spot','net_from_start_non_expanding_v1')")
        .bind(other_tenant).execute(&pool).await?;
    let other = Rig {
        tenant: other_tenant,
        accounting: BalanceAccounting {
            tenant_id: other_tenant,
            generation: GenerationCell::default(),
            ..rig.accounting.clone()
        },
        ..rig.clone()
    };
    ensure!(
        matches!(
            other.close(&pool, position, envelope(dec!(60000))).await,
            Err(DustRefusal::NotFound)
        ),
        "tenant"
    );
    let scoped = DustWriter {
        pool: &pool,
        accounting: &BalanceAccounting {
            account_scope: format!("{}-other", rig.scope),
            ..rig.accounting.clone()
        },
    };
    ensure!(
        matches!(
            scoped.close(&rig.request(position, envelope(dec!(60000)))).await,
            Err(DustRefusal::NotFound)
        ),
        "scope"
    );
    let mut request = rig.request(position, envelope(dec!(60000)));
    request.assets.symbol = "ETHUSDT";
    ensure!(
        matches!(rig.writer(&pool).close(&request).await, Err(DustRefusal::NotFound)),
        "symbol"
    );
    sqlx::query("INSERT INTO accounting_state (tenant_id,venue_id,budget_model) VALUES ($1,'binance:usdm','net_from_start_non_expanding_v1')")
        .bind(rig.tenant).execute(&pool).await?;
    let usdm = DustWriter {
        pool: &pool,
        accounting: &BalanceAccounting {
            venue: VenueId::new("binance:usdm"),
            ..rig.accounting.clone()
        },
    };
    let before = rig.version(&pool).await?;
    let result = usdm.close(&rig.request(position, envelope(dec!(60000)))).await;
    ensure!(matches!(result, Err(DustRefusal::NotFound)), "venue: {result:?}");
    rig.untouched(&pool, position, before).await?;

    // Another leg of the same tenant, venue, scope and symbol: a live stop
    // with an odd-asset fill, and an intent with no venue order.
    let neighbour = rig
        .leg(&pool, &Leg {
            orders: vec![example_a().orders[0].clone(), Order {
                live: true,
                ..order("stop", vec![Trade {
                    asset: "BNB",
                    ..sell(5, dec!(0.00003), AF, dec!(1))
                }])
            }],
            ..example_a()
        })
        .await?;
    rig.raw(&pool, &format!(
        "INSERT INTO order_intents (intent_id,tenant_id,venue_id,account_scope,client_order_id,position_id,kind,params,created_at)
         VALUES (gen_random_uuid(),'{}','binance:spot','{}','n-1','{neighbour}','exit','{{}}',now())",
        rig.tenant, rig.scope)).await?;

    let stop: String = sqlx::query_scalar(
        "SELECT exchange_order_id FROM venue_orders WHERE position_id = $1 AND kind = 'stop'",
    )
    .bind(position)
    .fetch_one(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    let collisions = [
        ("binance:spot", format!("{}-other", rig.scope), SYMBOL),
        ("binance:spot", rig.scope.clone(), "ETHUSDT"),
        ("binance:usdm", rig.scope.clone(), SYMBOL),
    ];
    for (venue, scope, symbol) in &collisions {
        sqlx::query("INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,last_client_order_id,owner,side,order_type,orig_qty,status,phase,executed_cum,fills_qty,last_checked_at,live_seen_at)
            VALUES ($1,$2,$3,$4,$5,$4,$4,'unauthored','SELL','LIMIT',5,'NEW','live',2,2,$6,$6)")
            .bind(venue).bind(scope).bind(symbol).bind(&stop).bind(rig.tenant).bind(nov(1))
            .execute(&mut *tx).await?;
        for asset in ["USDT", "BNB"] {
            sqlx::query("INSERT INTO order_fills VALUES ($1,$2,$3,$4,$5,$6,1,1,1,1,$7,$8,$8)")
                .bind(venue)
                .bind(scope)
                .bind(symbol)
                .bind(next())
                .bind(&stop)
                .bind(rig.tenant)
                .bind(asset)
                .bind(nov(7))
                .execute(&mut *tx)
                .await?;
        }
    }
    sqlx::query("INSERT INTO stream_suspensions (suspension_id,tenant_id,stream_key,stream_kind,error,suspended_at) VALUES (gen_random_uuid(),$1,$2,'position','e',now())")
        .bind(Uuid::now_v7()).bind(format!("position:{position}"))
        .execute(&mut *tx).await?;
    tx.commit().await?;
    let (row, _) = written(rig.close(&pool, position, envelope(dec!(60000))).await)?;
    ensure!(
        (row.entry_dust, row.write_off, row.pooled, row.last_fill_at)
            == (dec!(0.00000989), dec!(0.00007), dec!(0.00007989), nov(5)),
        "{row:?}"
    );
    Ok(())
}

/// PLAN-r4 §7.2: the cash writer's workload (10,000 fills, 200 legs, 2,000
/// intents, 500 sightings, 50 re-anchors) plus 20 closable legs in the same
/// tenant. The context statement's plan uses the fill index and scans neither
/// fills nor orders; each close holds the rows well inside 400 ms.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn dust_close_holds_the_rows_within_its_bound(pool: PgPool) -> Result<()> {
    let book = CashBook::new(&pool).await?;
    let counts = bound_fixture(&pool, &book).await?;
    ensure!(
        counts.0 >= 10_000
            && counts.1 >= 500
            && counts.2 >= 50
            && counts.3 >= 200
            && counts.4 >= 2_000,
        "{counts:?}"
    );
    let rig =
        Rig::with(&pool, book.tenant, book.scope.clone(), book.sample, book.epoch, true).await?;
    let mut positions = Vec::new();
    for _ in 0..20 {
        positions.push(rig.leg(&pool, &example_a()).await?);
    }
    sqlx::raw_sql("ANALYZE balance_legs, balance_leg_admissions, venue_orders, order_fills, order_intents, dust_ledger")
        .execute(&pool)
        .await?;
    let plan: Vec<String> = sqlx::query_scalar(&format!("EXPLAIN (ANALYZE, BUFFERS) {CONTEXT}"))
        .bind(rig.tenant)
        .bind(VenueId::BINANCE_SPOT)
        .bind(&rig.scope)
        .bind(SYMBOL)
        .bind(positions[0])
        .bind("BTC")
        .bind("USDT")
        .bind(Some(dec!(60000)))
        .bind(Some(dec!(5)))
        .fetch_all(&pool)
        .await?;
    let text = plan.join("\n");
    ensure!(text.contains("idx_order_fills_order"), "{text}");
    ensure!(
        !text.contains("Seq Scan on order_fills") && !text.contains("Seq Scan on venue_orders"),
        "{text}"
    );
    let execution = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("Execution Time: "))
        .and_then(|ms| Decimal::from_str_exact(ms.trim_end_matches(" ms")).ok())
        .expect("execution time");
    ensure!(execution < dec!(1000), "{execution} ms");
    let mut times = Vec::new();
    for position in &positions {
        let started = Instant::now();
        let result = rig.close(&pool, *position, envelope(dec!(60000))).await;
        times.push(started.elapsed());
        written(result)?;
    }
    times.sort();
    let (median, max) = (times[times.len() / 2], times[times.len() - 1]);
    eprintln!(
        "DUST_CLOSE_BOUND median_us={} max_us={} context_ms={execution} fills={} sightings={} reanchors={} legs={} intents={}\n{text}",
        median.as_micros(), max.as_micros(), counts.0, counts.1, counts.2, counts.3, counts.4
    );
    ensure!(max.as_millis() < 400, "{max:?}");
    Ok(())
}

/// A close as a caller retries it: a lock wait past 300 ms is retried.
async fn close_retrying(
    rig: &Rig,
    pool: &PgPool,
    position: Uuid,
) -> Result<DustClosed, DustRefusal> {
    for _ in 0..20 {
        match rig.close(pool, position, envelope(dec!(60000))).await {
            Err(DustRefusal::Ledger(LedgerError::Backend(_))) => continue,
            other => return other,
        }
    }
    Err(LedgerError::Backend("retries exhausted".into()).into())
}

/// A competing bumping writer: the key, the bump and the CAS held `hold` ms.
async fn bump_retrying(rig: &Rig, pool: &PgPool, hold: u64) -> Result<()> {
    for _ in 0..20 {
        let mut tx = pool.begin().await?;
        sqlx::query(BOUNDS).execute(&mut *tx).await?;
        if rig.accounting.advance(&mut tx).await.is_err() {
            continue;
        }
        tokio::time::sleep(std::time::Duration::from_millis(hold)).await;
        tx.commit().await?;
        return Ok(());
    }
    anyhow::bail!("bump retries exhausted")
}

/// A property over 32 schedules drawn by proptest with a fixed seed before
/// any await (as `tests/venue_ledger_trades/projected.rs`): concurrent closes
/// of three legs, interleaved with competing bumping writers. Each leg gets
/// exactly one dust row, written by exactly one call; every other call replays
/// it; the version moves once per write and once per bump, and the generation
/// follows it.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn concurrent_closes_and_writers_commit_once(pool: PgPool) -> Result<()> {
    let wide = PgPoolOptions::new()
        .max_connections(24)
        .connect_with((*pool.connect_options()).clone())
        .await?;
    let mut runner = TestRunner::new(Config {
        rng_seed: RngSeed::Fixed(0x86c0_d057),
        failure_persistence: None,
        ..Config::default()
    });
    let delays = || proptest::collection::vec(0_u64..20, 2..=4);
    let schedules = ([delays(), delays(), delays()], proptest::collection::vec(0_u64..=20, 1..=3));
    for seed in 0..32_u64 {
        let ([one, two, three], bumps) =
            schedules.new_tree(&mut runner).expect("bounded schedule").current();
        let rig = Rig::new(&wide, true).await?;
        let mut legs = Vec::new();
        for _ in 0..3 {
            legs.push(rig.leg(&wide, &example_a()).await?);
        }
        let before = rig.version(&wide).await?;
        let mut closes = Vec::new();
        for (position, delays) in legs.iter().zip([one, two, three]) {
            closes.extend(delays.into_iter().map(|delay| (*position, delay)));
        }
        let mut tasks = tokio::task::JoinSet::new();
        for (position, delay) in closes.iter().copied() {
            let (rig, wide) = (rig.clone(), wide.clone());
            tasks.spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                Some((position, close_retrying(&rig, &wide, position).await))
            });
        }
        for hold in bumps.iter().copied() {
            let (rig, wide) = (rig.clone(), wide.clone());
            tasks.spawn(async move {
                bump_retrying(&rig, &wide, hold).await.expect("a competing writer commits");
                None
            });
        }
        let mut results = Vec::new();
        while let Some(done) = tasks.join_next().await {
            results.extend(done?);
        }
        let mut writes = 0;
        for position in &legs {
            let stored = rig.stored(&wide, *position).await?.expect("one dust row");
            ensure!(stored.leg_closed_at == Some(stored.row.close_at), "seed {seed}: closed_at");
            let mine: Vec<_> = results.iter().filter(|(p, _)| p == position).collect();
            let written =
                mine.iter().filter(|(_, r)| matches!(r, Ok(DustClosed::Written { .. }))).count();
            ensure!(written == 1, "seed {seed}: {written} writes of one leg: {mine:?}");
            for (_, result) in mine {
                let row = match result {
                    Ok(DustClosed::Written { row, .. } | DustClosed::Replayed { row }) => row,
                    Err(refusal) => anyhow::bail!("seed {seed}: {refusal:?}"),
                };
                ensure!(*row == stored.row, "seed {seed}: {row:?} != {:?}", stored.row);
            }
            writes += 1;
        }
        let after = rig.version(&wide).await?;
        ensure!(
            after == before + writes + bumps.len() as i64,
            "seed {seed}: {before} -> {after}"
        );
        ensure!(rig.generation_version(&wide).await? == after, "seed {seed}: generation");
    }
    Ok(())
}

/// AF finer than a `Decimal` (a trigger of 65955.600000000000000000000001
/// at 10 bps) matters only to a fresh write-off priced at AF: a write-off
/// priced at a higher mark writes and its envelope-free retry replays, and a
/// sold-out close needs no price at all.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_fine_adverse_fill_refuses_only_a_write_off_priced_at_it(pool: PgPool) -> Result<()> {
    let fine = dec!(65955.600000000000000000000001);
    let rig = Rig::new(&pool, true).await?;
    let position = rig.leg(&pool, &Leg { trigger: fine, ..example_a() }).await?;
    let (row, _) = written(rig.close(&pool, position, envelope(dec!(70000))).await)?;
    ensure!(row.covered.map(|c| c.write_off_price) == Some(dec!(70000)), "{row:?}");
    let again = rig.close(&pool, position, None).await;
    ensure!(matches!(&again, Ok(DustClosed::Replayed { row: r }) if *r == row), "{again:?}");
    let sold = rig.leg(&pool, &Leg { trigger: fine, ..sold_out() }).await?;
    written(rig.close(&pool, sold, None).await)?;
    let priced_at_af = rig.leg(&pool, &Leg { trigger: fine, ..example_a() }).await?;
    let before = rig.version(&pool).await?;
    let result = rig.close(&pool, priced_at_af, envelope(dec!(60000))).await;
    ensure!(
        matches!(result, Err(DustRefusal::Ledger(LedgerError::Unrepresentable))),
        "{result:?}"
    );
    rig.untouched(&pool, priced_at_af, before).await?;
    Ok(())
}

//! 8l-6b proofs on PostgreSQL (8l PLAN-r4 §8 row 8l-6, split row 8l-6b):
//! v16's worked examples and distinguishing control 1 read end to end from
//! ledger rows; rows of another tenant, venue, scope, cohort, owner or
//! admission never read; every reader-side refusal; and the statement's one
//! round trip and bound at PLAN-r4 §7.2's cardinality. Fixture rows are
//! written directly under `session_replication_role = replica`: their writers
//! are other slices', and their foreign keys and insert triggers would each
//! need fixtures of their own. Every CHECK constraint still holds; the reader
//! runs as in production, inside a REPEATABLE READ snapshot.
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use anyhow::{ensure, Result};
use chrono::{TimeZone as _, Utc};
use robson_testkit::{daemon_process::database_url_through, db_proxy::DbProxy};
use rust_decimal_macros::dec;
use sqlx::{postgres::PgPoolOptions, PgPool, Postgres, Transaction};

use super::*;

const SYMBOL: &str = "BTCUSDT"; // A labelled fixture pair, never a policy restriction.
const ASSETS: &[CommissionAssets<'static>] = &[CommissionAssets {
    symbol: SYMBOL,
    base: "BTC",
    quote: "USDT",
}];
static IDS: AtomicU64 = AtomicU64::new(2_000_000);

fn next() -> String {
    IDS.fetch_add(1, Ordering::Relaxed).to_string()
}

/// Month M, November 2026.
fn m() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 11, 1).unwrap()
}

fn nov(day: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, day, 12, 0, 0).unwrap()
}

#[derive(Clone)]
struct Trade {
    at: DateTime<Utc>,
    qty: Decimal,
    price: Decimal,
    fee: Decimal,
    asset: &'static str,
}

fn buy(at: DateTime<Utc>, qty: Decimal, price: Decimal, fee: Decimal) -> Trade {
    Trade { at, qty, price, fee, asset: "BTC" }
}

fn sell(at: DateTime<Utc>, qty: Decimal, price: Decimal, fee: Decimal) -> Trade {
    Trade { at, qty, price, fee, asset: "USDT" }
}

#[derive(Clone)]
struct Order {
    kind: &'static str,
    trades: Vec<Trade>,
    /// Fills the venue reported beyond those booked: incomplete when > 0.
    missing: Decimal,
    /// An entry order of a superseded admission, not the current one.
    stale: bool,
    /// Still live at the venue (else terminal).
    live: bool,
}

fn order(kind: &'static str, trades: Vec<Trade>) -> Order {
    Order {
        kind,
        trades,
        missing: Decimal::ZERO,
        stale: false,
        live: false,
    }
}

#[derive(Clone)]
struct Dust {
    entry_dust: Decimal,
    write_off: Decimal,
    close_at: DateTime<Utc>,
    verdict: Option<&'static str>,
    /// The venue time of the leg's last fill, never E4's date.
    last_fill_at: DateTime<Utc>,
}

#[derive(Clone)]
struct Leg {
    cohort: NaiveDate,
    /// Q, C, B, final, X.
    partition: Option<(Decimal, Decimal, Decimal, bool, Decimal)>,
    orders: Vec<Order>,
    closed: bool,
    dust: Option<Dust>,
}

/// An entry of Q at C / Q on November 2, filled in one trade.
fn leg(q: Decimal, c: Decimal, b: Decimal, x: Decimal, sells: Vec<Trade>) -> Leg {
    let entry = order("entry", vec![buy(nov(2), q, c / q, b)]);
    let mut orders = vec![entry];
    orders.extend(sells.into_iter().map(|trade| order("sell", vec![trade])));
    Leg {
        cohort: m(),
        partition: Some((q, c, b, true, x)),
        orders,
        closed: false,
        dust: None,
    }
}

/// Close it on `day` writing off R, D = Q − B − X, with a valid verdict.
fn close(mut leg: Leg, day: u32, write_off: Decimal) -> Leg {
    let (q, _, b, _, x) = leg.partition.unwrap();
    leg.closed = true;
    leg.dust = Some(Dust {
        entry_dust: q - b - x,
        write_off,
        close_at: nov(day),
        verdict: Some("valid"),
        last_fill_at: nov(day),
    });
    leg
}

/// One tenant's balance-account venue.
struct Book {
    tenant: Uuid,
    venue: &'static str,
    scope: String,
}

impl Book {
    async fn new(pool: &PgPool) -> Result<Self> {
        Self::on(pool, Uuid::now_v7(), VenueId::BINANCE_SPOT).await
    }

    async fn on(pool: &PgPool, tenant: Uuid, venue: &'static str) -> Result<Self> {
        sqlx::query("INSERT INTO accounting_state (tenant_id,venue_id,budget_model) VALUES ($1,$2,'net_from_start_non_expanding_v1') ON CONFLICT DO NOTHING")
            .bind(tenant).bind(venue).execute(pool).await?;
        Ok(Self {
            tenant,
            venue,
            scope: format!("net-{}", Uuid::now_v7()),
        })
    }

    async fn read_in(
        &self,
        pool: &PgPool,
        isolation: &str,
        month: NaiveDate,
        assets: &[CommissionAssets<'_>],
    ) -> Result<Decimal, CohortNetError> {
        let mut tx = pool.begin().await.map_err(backend)?;
        sqlx::query(&format!("SET TRANSACTION ISOLATION LEVEL {isolation}"))
            .execute(&mut *tx)
            .await
            .map_err(backend)?;
        bound(&mut tx).await.map_err(backend)?;
        let venue = VenueId::new(self.venue);
        let query = CohortNetQuery {
            tenant_id: self.tenant,
            venue: &venue,
            month,
            assets,
        };
        let net = read_cohort_net(&mut tx, &query).await;
        tx.rollback().await.map_err(backend)?;
        net
    }

    async fn read(&self, pool: &PgPool) -> Result<Decimal, CohortNetError> {
        self.read_in(pool, "REPEATABLE READ", m(), ASSETS).await
    }

    async fn write(&self, pool: &PgPool, legs: &[Leg]) -> Result<Vec<Uuid>> {
        let mut tx = pool.begin().await?;
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await?;
        let mut positions = Vec::new();
        for leg in legs {
            positions.push(self.leg(&mut tx, leg).await?);
        }
        tx.commit().await?;
        Ok(positions)
    }

    async fn leg(&self, tx: &mut Transaction<'_, Postgres>, leg: &Leg) -> Result<Uuid> {
        let (position, admission) = (Uuid::now_v7(), Uuid::now_v7());
        let p = leg.partition;
        sqlx::query("INSERT INTO balance_legs (position_id,tenant_id,venue_id,account_scope,symbol,admission_intent_id,decided_month,cohort_month,target_trigger,gross_qty,acquisition_cost,base_commission,base_commission_final,executable_qty,consumed_cum,created_at,closed_at)
            VALUES ($1,$2,$3,$4,$5,$6,$7,$7,90,$8,$9,$10,$11,$12,0,$13,$14)")
            .bind(position).bind(self.tenant).bind(self.venue).bind(&self.scope).bind(SYMBOL).bind(admission)
            .bind(leg.cohort).bind(p.map(|p| p.0)).bind(p.map(|p| p.1)).bind(p.map(|p| p.2))
            .bind(p.is_some_and(|p| p.3)).bind(p.map(|p| p.4)).bind(nov(1))
            .bind(leg.closed.then(|| nov(28))).execute(&mut **tx).await?;
        for order in &leg.orders {
            let intent = if order.stale || order.kind != "entry" {
                Uuid::now_v7()
            } else {
                admission
            };
            self.order(tx, Some((position, intent)), order).await?;
        }
        if let Some(dust) = &leg.dust {
            let covered = (dust.write_off > Decimal::ZERO).then_some(true);
            let valid = dust.verdict == Some("valid");
            sqlx::query("INSERT INTO dust_ledger (position_id,tenant_id,venue_id,account_scope,symbol,entry_dust,write_off,pooled,close_at,close_clock_sample_id,close_clock_wall_delta_ms,close_clock_mono_delta_ms,close_clock_verdict,last_fill_at,loss_within_charge,unsellable_in_envelope,min_notional,write_off_price)
                VALUES ($1,$2,$3,$4,$5,$6,$7,$6+$7,$8,$9,$10,$10,$11,$12,$13,$13,$14,$14)")
                .bind(position).bind(self.tenant).bind(self.venue).bind(&self.scope).bind(SYMBOL)
                .bind(dust.entry_dust).bind(dust.write_off).bind(dust.close_at)
                .bind(valid.then(Uuid::now_v7)).bind(valid.then_some(0_i64)).bind(dust.verdict)
                .bind(dust.last_fill_at).bind(covered).bind(covered.map(|_| dec!(5)))
                .execute(&mut **tx).await?;
        }
        Ok(position)
    }

    /// The order (owned by the leg when `owner` is given, else unauthored)
    /// and its trades.
    async fn order(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        owner: Option<(Uuid, Uuid)>,
        order: &Order,
    ) -> Result<String> {
        let id = next();
        let side = if order.kind == "entry" { "BUY" } else { "SELL" };
        let booked: Decimal = order.trades.iter().map(|t| t.qty).sum();
        let executed = booked + order.missing;
        sqlx::query("INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,last_client_order_id,owner,intent_id,position_id,kind,side,order_type,orig_qty,stop_price,status,phase,executed_cum,fills_qty,last_checked_at,venue_time_ms,venue_update_time_ms,venue_transact_time_ms,venue_working_time_ms,live_seen_at,terminal_seen_at)
            VALUES ($1,$2,$3,$4,$5,$4,$4,$6,$7,$8,$9,$10,'LIMIT',$11,CASE WHEN $9 = 'stop' THEN 90 END,$14,$15,$16,$12,$13,0,0,0,0,$13,$17)")
            .bind(self.venue).bind(&self.scope).bind(SYMBOL).bind(&id).bind(self.tenant)
            .bind(if owner.is_some() { "leg" } else { "unauthored" }).bind(owner.map(|o| o.1)).bind(owner.map(|o| o.0))
            .bind(owner.map(|_| order.kind)).bind(side).bind(executed.max(dec!(1))).bind(booked).bind(nov(1))
            .bind(if order.live { "NEW" } else { "FILLED" }).bind(if order.live { "live" } else { "terminal" })
            .bind(executed).bind((!order.live).then(|| nov(1)))
            .execute(&mut **tx).await?;
        for trade in &order.trades {
            sqlx::query(
                "INSERT INTO order_fills VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$12)",
            )
            .bind(self.venue)
            .bind(&self.scope)
            .bind(SYMBOL)
            .bind(next())
            .bind(&id)
            .bind(self.tenant)
            .bind(trade.price)
            .bind(trade.qty)
            .bind(trade.qty * trade.price)
            .bind(trade.fee)
            .bind(trade.asset)
            .bind(trade.at)
            .execute(&mut **tx)
            .await?;
        }
        Ok(id)
    }
}

/// The caller's first statements after BEGIN (PLAN-r4 §7.2): lock ≤ 300 ms,
/// statement ≤ 1 s, idle ≤ 1 s.
async fn bound(tx: &mut Transaction<'_, Postgres>) -> Result<(), sqlx::Error> {
    sqlx::raw_sql("SET LOCAL lock_timeout = '300ms'; SET LOCAL statement_timeout = '1s'; SET LOCAL idle_in_transaction_session_timeout = '1s'")
        .execute(&mut **tx)
        .await
        .map(|_| ())
}

fn instant(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

fn control_one() -> Leg {
    leg(dec!(10), dec!(1000), dec!(0.1), dec!(9), vec![sell(
        nov(5),
        dec!(2),
        dec!(120),
        dec!(1),
    )])
}

/// v16 §3.7.2's worked examples, each a leg of cohort M written as rows,
/// read back to the digit; the cohort net is their exact sum.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn cohort_net_reads_the_worked_examples_from_rows(pool: PgPool) -> Result<()> {
    let (entry, af) = (dec!(73284.01), dec!(65889.6444));
    let a = leg(dec!(0.00011), dec!(8.0612411), dec!(0.00000011), dec!(0.0001), vec![sell(
        nov(5),
        dec!(0.00003),
        af,
        dec!(0.0019767),
    )]);
    let b = || leg(dec!(0.00008), dec!(5.8627208), dec!(0.00000008), dec!(0.00007), vec![]);
    let mut flatten = b();
    flatten
        .orders
        .push(order("sell", vec![sell(nov(3), dec!(0.00007), entry, dec!(0.0051299))]));
    let examples = [
        (close(a, 6, dec!(0.00007)), dec!(-6.086528468)),
        (close(flatten, 3, dec!(0)), dec!(-0.7379700)),
        (close(b(), 3, dec!(0.00007)), dec!(-5.8627208)),
    ];
    let mut total = Decimal::ZERO;
    for (leg, net) in &examples {
        let book = Book::new(&pool).await?;
        book.write(&pool, std::slice::from_ref(leg)).await?;
        ensure!(book.read(&pool).await == Ok(*net), "{net}");
        total += net;
    }
    let book = Book::new(&pool).await?;
    let legs: Vec<Leg> = examples.iter().map(|(leg, _)| leg.clone()).collect();
    book.write(&pool, &legs).await?;
    ensure!(total == dec!(-12.687219268));
    ensure!(book.read(&pool).await == Ok(total));
    Ok(())
}

/// Distinguishing control 1 from rows: unsold −100, a partial exit −61, the
/// close writing off R = 7 −761; an empty cohort is exactly zero.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn open_and_closed_legs_from_rows(pool: PgPool) -> Result<()> {
    let unsold = leg(dec!(10), dec!(1000), dec!(0.1), dec!(9), vec![]);
    for (leg, net) in [
        (unsold, dec!(-100)),
        (control_one(), dec!(-61)),
        (close(control_one(), 9, dec!(7)), dec!(-761)),
    ] {
        let book = Book::new(&pool).await?;
        book.write(&pool, &[leg]).await?;
        ensure!(book.read(&pool).await == Ok(net), "{net}");
    }
    let empty = Book::new(&pool).await?;
    ensure!(empty.read(&pool).await == Ok(Decimal::ZERO));
    Ok(())
}

/// Only the venue's legs of cohort M, their own orders of the current
/// admission and those orders' trades are read.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn foreign_rows_are_never_read(pool: PgPool) -> Result<()> {
    let book = Book::new(&pool).await?;
    let mut own = control_one();
    // A stale admission's entry filled in December would move E1 + E2 out of M.
    own.orders.push(Order {
        stale: true,
        ..order("entry", vec![buy(
            nov(30) + chrono::Days::new(2),
            dec!(1),
            dec!(1),
            dec!(0),
        )])
    });
    book.write(&pool, &[own]).await?;
    let mut earlier = control_one();
    earlier.cohort = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    book.write(&pool, &[earlier]).await?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    let unauthored = order("sell", vec![sell(nov(5), dec!(1), dec!(1), dec!(0))]);
    book.order(&mut tx, None, &unauthored).await?;
    tx.commit().await?;
    let other_tenant = Book::on(&pool, Uuid::now_v7(), book.venue).await?;
    other_tenant.write(&pool, &[control_one()]).await?;
    let other_venue = Book::on(&pool, book.tenant, "binance:spot-other").await?;
    other_venue.write(&pool, &[control_one()]).await?;
    let other_scope = Book {
        scope: format!("net-{}", Uuid::now_v7()),
        ..Book::on(&pool, book.tenant, book.venue).await?
    };
    other_scope.write(&pool, &[close(control_one(), 9, dec!(7))]).await?;
    // The cohort is the venue's: the other scope's leg of M counts (−761).
    ensure!(book.read(&pool).await == Ok(dec!(-822)));
    Ok(())
}

/// A fill belongs to its order's whole key: orders of another scope, symbol
/// or venue that share the leg's exchange order id never lend their fills.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn fills_never_leak_across_order_keys(pool: PgPool) -> Result<()> {
    let book = Book::new(&pool).await?;
    book.write(&pool, &[control_one()]).await?;
    let sell_order: String = sqlx::query_scalar(
        "SELECT exchange_order_id FROM venue_orders WHERE tenant_id = $1 AND kind = 'sell'",
    )
    .bind(book.tenant)
    .fetch_one(&pool)
    .await?;
    let other_venue = Book::on(&pool, book.tenant, "binance:spot-other").await?;
    for (venue, scope, symbol) in [
        (book.venue, format!("net-{}", Uuid::now_v7()), SYMBOL),
        (book.venue, book.scope.clone(), "ETHUSDT"),
        (other_venue.venue, book.scope.clone(), SYMBOL),
    ] {
        sqlx::raw_sql(&format!("
            SET session_replication_role = replica;
            INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,last_client_order_id,owner,side,order_type,orig_qty,status,phase,executed_cum,fills_qty,last_checked_at,live_seen_at,terminal_seen_at)
                VALUES ('{venue}','{scope}','{symbol}','{sell_order}','{tenant}','x','x','unauthored','SELL','LIMIT',5,'FILLED','terminal',5,5,now(),now(),now());
            INSERT INTO order_fills VALUES ('{venue}','{scope}','{symbol}','{trade}','{sell_order}','{tenant}',1000,5,5000,0,'USDT','2026-11-05T12:00:00Z','2026-11-05T12:00:00Z');
            RESET session_replication_role;", tenant = book.tenant, trade = next()))
            .execute(&pool)
            .await?;
    }
    ensure!(book.read(&pool).await == Ok(dec!(-61)));
    Ok(())
}

/// Every sell fill of every stop and sell order counts once, at its own
/// price and fee, when its venue time is in [M, M + 1): the first instant
/// counts, the next month's first instant does not, read through SQL.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn sells_across_orders_count_at_their_instants(pool: PgPool) -> Result<()> {
    let (first, last, next) = (
        instant("2026-11-01T00:00:00Z"),
        instant("2026-11-30T23:59:59.999999Z"),
        instant("2026-12-01T00:00:00Z"),
    );
    let mut sold = leg(dec!(10), dec!(1000), dec!(0.1), dec!(9), vec![]);
    sold.orders[0].trades = vec![
        buy(first, dec!(4), dec!(100), dec!(0.04)),
        buy(last, dec!(6), dec!(100), dec!(0.06)),
    ];
    sold.orders.push(order("stop", vec![
        sell(first, dec!(1), dec!(110), dec!(0.5)),
        sell(last, dec!(1), dec!(130), dec!(0.7)),
    ]));
    sold.orders.push(order("sell", vec![sell(next, dec!(2), dec!(90), dec!(0.3))]));
    sold.orders
        .push(order("sell", vec![sell(nov(15), dec!(1), dec!(105), dec!(0.2))]));
    let book = Book::new(&pool).await?;
    book.write(&pool, &[sold]).await?;
    // k = (Q − X) + 1 + 1 + 1 = 4 of VWAP 100; cash 109.5 + 129.3 + 104.8.
    ensure!(book.read(&pool).await == Ok(dec!(-56.4)));
    Ok(())
}

/// E1 + E2 is dated at the entry's last fill: an entry finishing at the next
/// month's first instant charges nothing in M, while one finishing at M's
/// last microsecond charges −(Q − X) × VWAP.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_entry_is_dated_at_its_last_fill(pool: PgPool) -> Result<()> {
    let (last, next) = (instant("2026-11-30T23:59:59.999999Z"), instant("2026-12-01T00:00:00Z"));
    for (end, net) in [(next, Decimal::ZERO), (last, dec!(-100))] {
        let mut entry = leg(dec!(10), dec!(1000), dec!(0.1), dec!(9), vec![]);
        entry.orders[0].trades = vec![
            buy(last, dec!(4), dec!(100), dec!(0.04)),
            buy(end, dec!(6), dec!(100), dec!(0.06)),
        ];
        let book = Book::new(&pool).await?;
        book.write(&pool, &[entry]).await?;
        ensure!(book.read(&pool).await == Ok(net), "{end}");
    }
    Ok(())
}

/// E4 is dated at the close's Robson time, not at the leg's last fill.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_write_off_is_dated_at_the_close(pool: PgPool) -> Result<()> {
    for (close_at, net) in [
        (instant("2026-12-01T00:00:00Z"), dec!(-61)),
        (nov(9), dec!(-761)),
    ] {
        let mut closed = close(control_one(), 9, dec!(7));
        let dust = closed.dust.as_mut().unwrap();
        (dust.close_at, dust.last_fill_at) = (close_at, nov(5));
        let book = Book::new(&pool).await?;
        book.write(&pool, &[closed]).await?;
        ensure!(book.read(&pool).await == Ok(net), "{close_at}");
    }
    Ok(())
}

/// A leg proven never to have executed (terminal entry, nothing executed or
/// booked, no sell, no dust row) moved no cash: it adds exactly nothing,
/// open or closed, while a live unfilled entry refuses the month.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_never_executed_leg_adds_nothing(pool: PgPool) -> Result<()> {
    let never = |closed| Leg {
        cohort: m(),
        partition: None,
        orders: vec![order("entry", vec![])],
        closed,
        dust: None,
    };
    let book = Book::new(&pool).await?;
    book.write(&pool, &[control_one(), never(false), never(true)]).await?;
    ensure!(book.read(&pool).await == Ok(dec!(-61)));
    let live = Leg {
        orders: vec![Order { live: true, ..order("entry", vec![]) }],
        ..never(false)
    };
    let book = Book::new(&pool).await?;
    let positions = book.write(&pool, &[control_one(), live]).await?;
    let net = book.read(&pool).await;
    ensure!(
        net == Err(CohortNetError::Refused {
            position_id: positions[1],
            reason: LegRefusal::EntryUnfilled
        }),
        "{net:?}"
    );
    Ok(())
}

type Expect = Box<dyn Fn(Result<Decimal, CohortNetError>) -> bool>;

/// Every reader-side refusal is no answer, never a number.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn refusals_from_rows(pool: PgPool) -> Result<()> {
    let refused = |reason| move |net: Result<Decimal, CohortNetError>| matches!(net, Err(CohortNetError::Refused { reason: r, .. }) if r == reason);
    let mut provisional = control_one();
    provisional.partition = provisional.partition.map(|p| (p.0, p.1, p.2, false, p.4));
    let mut unfilled = control_one();
    unfilled.partition = None;
    unfilled.orders = vec![Order { live: true, ..order("entry", vec![]) }];
    let mut unfilled_terminal_sold = unfilled.clone();
    unfilled_terminal_sold.orders = vec![
        order("entry", vec![]),
        order("sell", vec![sell(nov(5), dec!(1), dec!(1), dec!(0))]),
    ];
    let mut no_entry = control_one();
    no_entry.orders.remove(0);
    let mut entry_incomplete = control_one();
    entry_incomplete.orders[0].missing = dec!(1);
    let mut sell_incomplete = control_one();
    sell_incomplete.orders[1].missing = dec!(0.5);
    let mut odd_asset = control_one();
    odd_asset.orders[1].trades[0].asset = "BNB";
    let mut unproven = close(control_one(), 9, dec!(7));
    unproven.dust.as_mut().unwrap().verdict = Some("invalid");
    let mut unstamped = close(control_one(), 9, dec!(7));
    unstamped.dust.as_mut().unwrap().verdict = None;
    let mut undusted = close(control_one(), 9, dec!(7));
    undusted.dust = None;
    let mut reopened = close(control_one(), 9, dec!(7));
    reopened.closed = false;
    let mut wrong_d = close(control_one(), 9, dec!(7));
    wrong_d.dust.as_mut().unwrap().entry_dust = dec!(0.8);
    let deficit = leg(dec!(10), dec!(1000), dec!(0.1), dec!(1), vec![sell(
        nov(5),
        dec!(2),
        dec!(120),
        dec!(1),
    )]);
    let cases: Vec<(&str, Leg, Expect)> = vec![
        (
            "provisional",
            provisional,
            Box::new(refused(LegRefusal::Net(NetRefusal::ProvisionalFee))),
        ),
        ("unfilled", unfilled, Box::new(refused(LegRefusal::EntryUnfilled))),
        (
            "unexecuted, sold",
            unfilled_terminal_sold,
            Box::new(refused(LegRefusal::EntryUnfilled)),
        ),
        ("no entry", no_entry, Box::new(refused(LegRefusal::EntryNotSingle))),
        (
            "entry incomplete",
            entry_incomplete,
            Box::new(refused(LegRefusal::IncompleteFills)),
        ),
        (
            "sell incomplete",
            sell_incomplete,
            Box::new(refused(LegRefusal::IncompleteFills)),
        ),
        ("odd asset", odd_asset, Box::new(refused(LegRefusal::UnexpectedAsset))),
        ("invalid verdict", unproven, Box::new(refused(LegRefusal::CloseUnproven))),
        ("no verdict", unstamped, Box::new(refused(LegRefusal::CloseUnproven))),
        ("closed, no dust", undusted, Box::new(refused(LegRefusal::CloseMismatch))),
        ("dust, open", reopened, Box::new(refused(LegRefusal::CloseMismatch))),
        ("wrong D", wrong_d, Box::new(refused(LegRefusal::DustDisagrees))),
        ("deficit", deficit, Box::new(refused(LegRefusal::Net(NetRefusal::Deficit)))),
    ];
    for (name, bad, expected) in cases {
        let book = Book::new(&pool).await?;
        book.write(&pool, &[control_one(), bad]).await?;
        let net = book.read(&pool).await;
        ensure!(expected(net.clone()), "{name}: {net:?}");
    }

    let book = Book::new(&pool).await?;
    book.write(&pool, &[control_one()]).await?;
    let committed = book.read_in(&pool, "READ COMMITTED", m(), ASSETS).await;
    ensure!(matches!(committed, Err(CohortNetError::Snapshot(_))), "{committed:?}");
    let serializable = book.read_in(&pool, "SERIALIZABLE", m(), ASSETS).await;
    ensure!(serializable == Ok(dec!(-61)), "{serializable:?}");
    let mid_month = m().succ_opt().unwrap();
    let misnamed = book.read_in(&pool, "REPEATABLE READ", mid_month, ASSETS).await;
    ensure!(matches!(misnamed, Err(CohortNetError::Store(LedgerError::InvalidEvidence(_)))));
    let twice = [ASSETS[0], ASSETS[0]];
    let duplicate = book.read_in(&pool, "REPEATABLE READ", m(), &twice).await;
    ensure!(matches!(duplicate, Err(CohortNetError::Store(LedgerError::InvalidEvidence(_)))));
    let unlisted = book.read_in(&pool, "REPEATABLE READ", m(), &[]).await;
    ensure!(
        matches!(
            unlisted,
            Err(CohortNetError::Refused { reason: LegRefusal::UnexpectedAsset, .. })
        ),
        "{unlisted:?}"
    );
    let unknown = Book {
        tenant: Uuid::now_v7(),
        ..Book::on(&pool, book.tenant, book.venue).await?
    };
    let unknown = unknown.read(&pool).await;
    ensure!(
        unknown == Err(CohortNetError::Store(LedgerError::NoAccountingRow)),
        "{unknown:?}"
    );
    Ok(())
}

/// Predicates the schema already implies (M36's ownership CHECK and the
/// order and fill foreign keys) stay explicit: a mutant dropping one is
/// equivalent on valid rows, so their presence is the guard.
#[test]
fn cohort_facts_keep_their_scope_predicates() {
    for predicate in [
        "(o.tenant_id, o.venue_id, o.account_scope, o.symbol, o.position_id, o.owner)",
        "= ($1, $2, g.account_scope, g.symbol, g.position_id, 'leg')",
        "(t.venue_id, t.account_scope, t.symbol, t.exchange_order_id, t.tenant_id)",
        "= (o.venue_id, o.account_scope, o.symbol, o.exchange_order_id, $1)",
        "(l.tenant_id, l.venue_id, l.cohort_month) = ($1, $2, $3::DATE)",
        "o.intent_id = g.admission_intent_id",
    ] {
        assert!(COHORT_FACTS.contains(predicate), "{predicate}");
    }
}

#[test]
fn cohort_facts_never_select_venue_times() {
    let sql = COHORT_FACTS.to_ascii_lowercase();
    for word in [
        "venue_time_ms",
        "venue_update_time_ms",
        "venue_transact_time_ms",
        "venue_working_time_ms",
        "last_fill_at",
        "for update",
        "for share",
        "for no key",
        "insert ",
        "update ",
        "delete ",
    ] {
        assert!(!sql.contains(word), "{word}");
    }
}

/// One statement on the caller's connection, within §7.2's bound at its
/// cardinality: 200 legs of cohort M, each an entry and nine stops with five
/// trades apiece (10,000 fills), beside 2,000 intents of the venue.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn cohort_net_is_one_statement_within_its_bound(pool: PgPool) -> Result<()> {
    let book = Book::new(&pool).await?;
    let (tenant, scope) = (book.tenant, &book.scope);
    sqlx::raw_sql(&format!("
        SET session_replication_role = replica;
        CREATE TEMP TABLE g AS SELECT n, ('10000000-0000-0000-0000-'||lpad(n::text,12,'0'))::uuid AS p,
            ('20000000-0000-0000-0000-'||lpad(n::text,12,'0'))::uuid AS a FROM generate_series(1,200) n;
        INSERT INTO balance_legs (position_id,tenant_id,venue_id,account_scope,symbol,admission_intent_id,decided_month,cohort_month,target_trigger,gross_qty,acquisition_cost,base_commission,base_commission_final,executable_qty,consumed_cum,created_at)
            SELECT p,'{tenant}','binance:spot','{scope}','{SYMBOL}',a,'2026-11-01','2026-11-01',90,1,100,0.001,true,0.9,0,'2026-11-01T00:00:00Z' FROM g;
        CREATE TEMP TABLE j AS SELECT g.p, g.a, g.n, k, ('30000000-0000-0000-'||lpad(g.n::text,4,'0')||'-'||lpad(k::text,12,'0'))::uuid AS i
            FROM g, generate_series(1,10) k;
        INSERT INTO order_intents (intent_id,tenant_id,venue_id,account_scope,client_order_id,position_id,kind,cancels_order_id,params,venue_outcome,cancel_class,created_at)
            SELECT CASE WHEN k=1 THEN a ELSE i END,'{tenant}','binance:spot','{scope}',i::text,p,CASE WHEN k=1 THEN 'entry' ELSE 'protection' END,
                   NULL,'{{}}','success',NULL,'2026-11-02T00:00:00Z' FROM j;
        INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,last_client_order_id,owner,intent_id,position_id,kind,side,order_type,orig_qty,stop_price,status,phase,executed_cum,fills_qty,last_checked_at,live_seen_at,terminal_seen_at)
            SELECT 'binance:spot','{scope}','{SYMBOL}',(1000000000+(n-1)*10+k)::text,'{tenant}',i::text,i::text,'leg',
                   CASE WHEN k=1 THEN a ELSE i END,p,CASE WHEN k=1 THEN 'entry' ELSE 'stop' END,CASE WHEN k=1 THEN 'BUY' ELSE 'SELL' END,
                   'STOP_LOSS_LIMIT',1,CASE WHEN k>1 THEN 90 END,'FILLED','terminal',
                   CASE WHEN k=1 THEN 1 ELSE 0.05 END,CASE WHEN k=1 THEN 1 ELSE 0.05 END,
                   '2026-11-03T00:00:00Z','2026-11-02T00:00:00Z','2026-11-03T00:00:00Z' FROM j;
        INSERT INTO order_fills SELECT 'binance:spot','{scope}','{SYMBOL}',(o.exchange_order_id::bigint*10+t)::text,o.exchange_order_id,
                   '{tenant}',100,CASE o.side WHEN 'BUY' THEN 0.2 ELSE 0.01 END,1,CASE o.side WHEN 'BUY' THEN 0.0002 ELSE 0.0001 END,
                   CASE o.side WHEN 'BUY' THEN 'BTC' ELSE 'USDT' END,'2026-11-02T12:00:00Z'::timestamptz + t * interval '1 minute','2026-11-03T00:00:00Z'
            FROM venue_orders o, generate_series(1,5) t WHERE o.tenant_id='{tenant}';
        INSERT INTO order_intents (intent_id,tenant_id,venue_id,account_scope,client_order_id,position_id,kind,cancels_order_id,params,venue_outcome,cancel_class,created_at)
            SELECT md5(i::text)::uuid,'{tenant}','binance:spot','{scope}',md5(i::text),p,'cancel','1','{{}}','success','cancelled','2026-11-02T00:00:00Z' FROM j WHERE k<=10;
        RESET session_replication_role;
        ANALYZE balance_legs, dust_ledger, venue_orders, order_fills, order_intents;
    ")).execute(&pool).await?;
    let counts: (i64, i64, i64) = sqlx::query_as("SELECT (SELECT count(*) FROM balance_legs),(SELECT count(*) FROM order_intents),(SELECT count(*) FROM order_fills)")
        .fetch_one(&pool).await?;
    ensure!(counts.0 >= 200 && counts.1 >= 2_000 && counts.2 >= 10_000, "{counts:?}");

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
    let mut tx = proxied.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *tx)
        .await?;
    bound(&mut tx).await?;
    let venue = VenueId::new(VenueId::BINANCE_SPOT);
    let query = CohortNetQuery {
        tenant_id: tenant,
        venue: &venue,
        month: m(),
        assets: ASSETS,
    };
    proxy.enable_exact_query_trace(32);
    let mut times = Vec::new();
    for _ in 0..21 {
        let started = Instant::now();
        let net = read_cohort_net(&mut tx, &query).await;
        times.push(started.elapsed());
        // Per leg: k = (1 − 0.9) + 45 × 0.01 = 0.55 of C = 100 charged, 45
        // sells of 0.01 at 100 less 0.0001 each: 44.9955 − 55 = −10.0045.
        ensure!(net == Ok(dec!(-2000.9)), "{net:?}");
    }
    let trace = proxy.query_trace();
    ensure!(
        trace.len() == 21 && trace.iter().all(|sql| sql == COHORT_FACTS),
        "one statement per read: {trace:?}"
    );
    tx.rollback().await?;
    times.sort();
    ensure!(times[20] < Duration::from_millis(1000), "slowest read {:?}", times[20]);
    let [symbols, _, quotes] = asset_columns(ASSETS)?;
    let plan: Vec<String> =
        sqlx::query_scalar(&format!("EXPLAIN (ANALYZE, BUFFERS) {COHORT_FACTS}"))
            .bind(tenant)
            .bind(venue.as_str())
            .bind(m())
            .bind(&symbols)
            .bind(&quotes)
            .fetch_all(&pool)
            .await?;
    ensure!(plan.iter().any(|line| line.contains("idx_order_fills_order")), "{plan:#?}");
    eprintln!(
        "COHORT_FACTS_BOUND median_us={} max_us={} legs={} intents={} fills={}\n{}",
        times[10].as_micros(),
        times[20].as_micros(),
        counts.0,
        counts.1,
        counts.2,
        plan.join("\n")
    );
    Ok(())
}

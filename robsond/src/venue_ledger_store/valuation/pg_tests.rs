//! 8l-6d2 proofs on PostgreSQL (8l-6d2 DESIGN §5): the open book read from
//! ledger rows equals the pure valuation of the same facts and the hand
//! oracles; rows of another tenant, venue, leg or admission and terminal
//! stops never enter it; every reader-side refusal; and the statement's one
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
use chrono::{DateTime, TimeZone as _, Utc};
use robson_exec::balance_valuation::{LegRefusal, Partition, RecoveryState, Terms};
use robson_testkit::{daemon_process::database_url_through, db_proxy::DbProxy};
use rust_decimal_macros::dec;
use sqlx::{postgres::PgPoolOptions, PgPool, Postgres, Transaction};

use super::*;
use crate::venue_ledger_store::cash::pg_tests::{bound_fixture, Book as CashBook};

const SYMBOL: &str = "BTCUSDT"; // A labelled fixture pair, never a policy restriction.
const MARK: Decimal = dec!(80000);
static IDS: AtomicU64 = AtomicU64::new(5_000_000);

fn next() -> String {
    IDS.fetch_add(1, Ordering::Relaxed).to_string()
}

/// Month K, December 2026.
fn k() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 1).unwrap()
}

fn november() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 11, 1).unwrap()
}

fn at(day: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, day, 12, 0, 0).unwrap()
}

#[derive(Clone)]
struct Stop {
    trigger: Decimal,
    terminal: bool,
}

#[derive(Clone)]
struct Leg {
    symbol: &'static str,
    cohort: Option<NaiveDate>,
    recovery: Option<&'static str>,
    /// Q, C, B, X.
    partition: Option<(Decimal, Decimal, Decimal, Decimal)>,
    consumed: Decimal,
    target: Decimal,
    reserve: Decimal,
    charge: Decimal,
    /// The current admission's entry order: terminal or not.
    entry: Option<bool>,
    /// That entry's executed quantity and whether a fill of it is booked.
    entry_executed: Decimal,
    entry_fill: bool,
    /// An entry order of a superseded admission, live.
    stale_entry: bool,
    stops: Vec<Stop>,
    closed: bool,
    pooled: Option<Decimal>,
}

/// v16 §3.8.3's leg: Q 0.00011 at 73,284.01, X 0.0001, target 65,955.60,
/// R̂ 0.00008, a 6.7521, settled with its live stop at the target.
fn settled() -> Leg {
    Leg {
        symbol: SYMBOL,
        cohort: Some(k()),
        recovery: None,
        partition: Some((dec!(0.00011), dec!(8.0612411), dec!(0.00000011), dec!(0.0001))),
        consumed: Decimal::ZERO,
        target: dec!(65955.60),
        reserve: dec!(0.00008),
        charge: dec!(6.7521),
        entry: Some(true),
        entry_executed: Decimal::ZERO,
        entry_fill: false,
        stale_entry: false,
        stops: vec![Stop { trigger: dec!(65955.60), terminal: false }],
        closed: false,
        pooled: None,
    }
}

/// A closed leg with its dust row of W = `pooled`.
fn pooled(pooled: Decimal) -> Leg {
    Leg {
        closed: true,
        pooled: Some(pooled),
        stops: vec![Stop { trigger: dec!(65955.60), terminal: true }],
        ..settled()
    }
}

/// The pure function's view of a written leg.
fn facts(position_id: Uuid, leg: &Leg) -> OpenLeg {
    let recovery_state = leg.recovery.map(|state| match state {
        "entry_unknown" => RecoveryState::EntryUnknown,
        "orders_outstanding" => RecoveryState::OrdersOutstanding,
        "unprotected" => RecoveryState::Unprotected,
        "unresolved" => RecoveryState::Unresolved,
        "unresolved_locked" => RecoveryState::UnresolvedLocked,
        _ => RecoveryState::CancelUncertain,
    });
    OpenLeg {
        position_id,
        symbol: leg.symbol.into(),
        cohort_month: leg.cohort,
        recovery_state,
        partition: leg.partition.map(|(gross, cost, _, executable)| Partition {
            gross,
            cost,
            executable,
        }),
        consumed: leg.consumed,
        terms: Terms {
            taker_bps: dec!(10),
            gap_bps: dec!(10),
            remainder_reserve: leg.reserve,
            admission_charge: leg.charge,
        },
        entry_terminal: leg.entry == Some(true),
        never_executed: leg.partition.is_none()
            && leg.consumed.is_zero()
            && leg.entry == Some(true)
            && leg.entry_executed.is_zero()
            && !leg.entry_fill
            && !leg.stale_entry
            && leg.stops.iter().all(|s| s.terminal),
        target_trigger: leg.target,
        stop_triggers: leg.stops.iter().filter(|s| !s.terminal).map(|s| s.trigger).collect(),
    }
}

/// One tenant's balance-account venue and scope.
struct Fixture {
    tenant: Uuid,
    venue: &'static str,
    scope: String,
}

impl Fixture {
    async fn new(pool: &PgPool) -> Result<Self> {
        Self::on(pool, Uuid::now_v7(), VenueId::BINANCE_SPOT).await
    }

    async fn on(pool: &PgPool, tenant: Uuid, venue: &'static str) -> Result<Self> {
        sqlx::query("INSERT INTO accounting_state (tenant_id,venue_id,budget_model) VALUES ($1,$2,'net_from_start_non_expanding_v1') ON CONFLICT DO NOTHING")
            .bind(tenant).bind(venue).execute(pool).await?;
        Ok(Self {
            tenant,
            venue,
            scope: format!("value-{}", Uuid::now_v7()),
        })
    }

    async fn read_in(
        &self,
        pool: &PgPool,
        isolation: &str,
        marks: &[(&str, Decimal)],
    ) -> Result<OpenBook, ValuationError> {
        let mut tx = pool.begin().await.map_err(backend)?;
        sqlx::query(&format!("SET TRANSACTION ISOLATION LEVEL {isolation}"))
            .execute(&mut *tx)
            .await
            .map_err(backend)?;
        bound(&mut tx).await.map_err(backend)?;
        let venue = VenueId::new(self.venue);
        let query = ValuationQuery {
            tenant_id: self.tenant,
            venue: &venue,
            month: k(),
            marks,
        };
        let book = read_valuation(&mut tx, &query).await;
        tx.rollback().await.map_err(backend)?;
        book
    }

    async fn read_month(
        &self,
        pool: &PgPool,
        month: NaiveDate,
    ) -> Result<OpenBook, ValuationError> {
        let mut tx = pool.begin().await.map_err(backend)?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            .execute(&mut *tx)
            .await
            .map_err(backend)?;
        let venue = VenueId::new(self.venue);
        let query = ValuationQuery {
            tenant_id: self.tenant,
            venue: &venue,
            month,
            marks: &[(SYMBOL, MARK)],
        };
        let book = read_valuation(&mut tx, &query).await;
        tx.rollback().await.map_err(backend)?;
        book
    }

    async fn read(&self, pool: &PgPool) -> Result<OpenBook, ValuationError> {
        self.read_in(pool, "REPEATABLE READ", &[(SYMBOL, MARK), ("ETHUSDT", dec!(3000))])
            .await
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
        let decided = leg.cohort.unwrap_or(november());
        sqlx::query("INSERT INTO balance_leg_admissions (entry_intent_id,position_id,tenant_id,venue_id,account_scope,symbol,decided_month,taker_bps,gap_bps,notional_margin_bps,min_notional,lot_step,fee_asset_policy,envelope_source,envelope_as_of,envelope_hash,planned_qty,requested_qty,reference_price,remainder_reserve,admission_charge,initial_trigger,created_at)
            VALUES ($1,$2,$3,$4,$5,$6,$7,10,10,200,5,0.00001,'base','fixture rules',$8,'fixture-hash',0.0001,0.00011,73284.01,$9,$10,65955.60,$8)")
            .bind(admission).bind(position).bind(self.tenant).bind(self.venue).bind(&self.scope).bind(leg.symbol)
            .bind(decided).bind(at(1)).bind(leg.reserve).bind(leg.charge)
            .execute(&mut **tx).await?;
        let p = leg.partition;
        sqlx::query("INSERT INTO balance_legs (position_id,tenant_id,venue_id,account_scope,symbol,admission_intent_id,decided_month,cohort_month,target_trigger,gross_qty,acquisition_cost,base_commission,base_commission_final,executable_qty,consumed_cum,recovery_state,created_at,closed_at)
            VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18)")
            .bind(position).bind(self.tenant).bind(self.venue).bind(&self.scope).bind(leg.symbol).bind(admission)
            .bind(decided).bind(leg.cohort).bind(leg.target)
            .bind(p.map(|p| p.0)).bind(p.map(|p| p.1)).bind(p.map(|p| p.2)).bind(p.is_some())
            .bind(p.map(|p| p.3)).bind(leg.consumed).bind(leg.recovery).bind(at(1))
            .bind(leg.closed.then(|| at(20)))
            .execute(&mut **tx).await?;
        if let Some(terminal) = leg.entry {
            let id =
                self.order(tx, position, admission, None, terminal, leg.entry_executed).await?;
            if leg.entry_fill {
                sqlx::query("INSERT INTO order_fills VALUES ($1,$2,$3,$4,$5,$6,1,0.00000001,0.00000001,0,'BTC',$7,$7)")
                    .bind(self.venue).bind(&self.scope).bind(SYMBOL).bind(next()).bind(&id).bind(self.tenant)
                    .bind(at(1))
                    .execute(&mut **tx).await?;
            }
        }
        if leg.stale_entry {
            self.order(tx, position, Uuid::now_v7(), None, false, Decimal::ZERO).await?;
        }
        for stop in &leg.stops {
            self.order(
                tx,
                position,
                Uuid::now_v7(),
                Some(stop.trigger),
                stop.terminal,
                Decimal::ZERO,
            )
            .await?;
        }
        if let Some(pooled) = leg.pooled {
            sqlx::query("INSERT INTO dust_ledger (position_id,tenant_id,venue_id,account_scope,symbol,entry_dust,write_off,pooled,close_at,last_fill_at)
                VALUES ($1,$2,$3,$4,$5,$6,0,$6,$7,$7)")
                .bind(position).bind(self.tenant).bind(self.venue).bind(&self.scope).bind(leg.symbol)
                .bind(pooled).bind(at(20))
                .execute(&mut **tx).await?;
        }
        Ok(position)
    }

    async fn order(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        position: Uuid,
        intent: Uuid,
        // None: the entry; Some(trigger): a stop.
        stop: Option<Decimal>,
        terminal: bool,
        executed: Decimal,
    ) -> Result<String> {
        let (kind, trigger) = (if stop.is_some() { "stop" } else { "entry" }, stop);
        let id = next();
        sqlx::query("INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,last_client_order_id,owner,intent_id,position_id,kind,side,order_type,orig_qty,stop_price,status,phase,executed_cum,fills_qty,last_checked_at,live_seen_at,terminal_seen_at)
            VALUES ($1,$2,$3,$4,$5,$4,$4,'leg',$6,$7,$8,$9,'LIMIT',1,$10,$11,$12,$15,0,$13,$13,$14)")
            .bind(self.venue).bind(&self.scope).bind(SYMBOL).bind(&id).bind(self.tenant)
            .bind(intent).bind(position).bind(kind).bind(if kind == "entry" { "BUY" } else { "SELL" }).bind(trigger)
            .bind(if terminal { "CANCELED" } else { "NEW" }).bind(if terminal { "terminal" } else { "live" })
            .bind(at(1)).bind(terminal.then(|| at(2))).bind(executed)
            .execute(&mut **tx).await?;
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

/// The ledger's book equals the pure valuation of the same facts and the
/// hand oracles; foreign rows, terminal stops and stale admissions never
/// enter it.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn valuation_reads_the_ledger_it_values(pool: PgPool) -> Result<()> {
    let fixture = Fixture::new(&pool).await?;
    // Own settled leg, its old live stop below a raised target: λ at 65,955.60.
    let mut raised = settled();
    raised.target = dec!(70000);
    raised.stops.push(Stop { trigger: dec!(60000), terminal: true });
    // Own in-flight leg: no partition, its entry live; a stale admission's
    // entry would make it two orders.
    let in_flight = Leg {
        partition: None,
        entry: Some(false),
        stale_entry: true,
        stops: vec![],
        ..settled()
    };
    let unresolved = Leg {
        recovery: Some("unresolved"),
        ..settled()
    };
    let carried = Leg { cohort: Some(november()), ..settled() };
    let legs = [
        raised,
        in_flight,
        unresolved,
        carried,
        pooled(dec!(0.00007992)),
        pooled(dec!(0.9)),
    ];
    let positions = fixture.write(&pool, &legs).await?;
    // Another scope's closed leg pools apart; another tenant, venue are unread.
    let other_scope = Fixture {
        scope: format!("value-{}", Uuid::now_v7()),
        ..Fixture::on(&pool, fixture.tenant, fixture.venue).await?
    };
    other_scope.write(&pool, &[pooled(dec!(0.5))]).await?;
    Fixture::on(&pool, Uuid::now_v7(), fixture.venue)
        .await?
        .write(&pool, &[settled(), pooled(dec!(7))])
        .await?;
    Fixture::on(&pool, fixture.tenant, "binance:spot-other")
        .await?
        .write(&pool, &[settled(), pooled(dec!(7))])
        .await?;

    let book = fixture.read(&pool).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut open: Vec<OpenLeg> = positions
        .iter()
        .zip(&legs)
        .filter(|(_, leg)| !leg.closed)
        .map(|(p, leg)| facts(*p, leg))
        .collect();
    open.sort_by_key(|leg| leg.position_id);
    let expected = value_open_legs(&open, k(), &[(SYMBOL, MARK)])?;
    ensure!(book.valuation == expected, "{:?}\n{:?}", book.valuation, expected);
    // Oracles: λ 6.019254305888 (settled at the old stop), a 6.7521 (in
    // flight), G × mark 8 (unresolved), carried nothing.
    ensure!(
        book.valuation.latent == dec!(6.019254305888) + dec!(6.7521) + dec!(8),
        "{}",
        book.valuation.latent
    );
    ensure!(book.valuation.marked_inventory == dec!(24));
    ensure!(book.valuation.unrealized == dec!(3) * dec!(0.0001) * (MARK - dec!(73284.01)));
    let mut scopes: Vec<(String, Decimal)> =
        book.pools.iter().map(|p| (p.scope.clone(), p.w_pool)).collect();
    scopes.sort();
    let mut want = vec![
        (fixture.scope.clone(), dec!(0.90007992)),
        (other_scope.scope.clone(), dec!(0.5)),
    ];
    want.sort();
    ensure!(scopes == want, "{scopes:?}");
    ensure!(book.pools.iter().all(|p| p.symbol == SYMBOL));
    Ok(())
}

/// The trigger set is read from the leg's own non-terminal stops: a terminal
/// stop, or another leg's live stop, never prices this leg.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn only_the_legs_own_live_stops_price_it(pool: PgPool) -> Result<()> {
    let target_only = Leg {
        target: dec!(70000),
        stops: vec![],
        ..settled()
    };
    let expected = {
        let fixture = Fixture::new(&pool).await?;
        fixture.write(&pool, std::slice::from_ref(&target_only)).await?;
        fixture.read(&pool).await.map_err(|e| anyhow::anyhow!("{e}"))?.valuation.latent
    };
    // A terminal stop lower than the target leaves the price at the target.
    let fixture = Fixture::new(&pool).await?;
    let terminal = Leg {
        stops: vec![Stop { trigger: dec!(60000), terminal: true }],
        ..target_only.clone()
    };
    fixture.write(&pool, &[terminal]).await?;
    ensure!(
        fixture.read(&pool).await.map_err(|e| anyhow::anyhow!("{e}"))?.valuation.latent == expected
    );
    // Another leg's live low stop prices only that leg.
    let fixture = Fixture::new(&pool).await?;
    let other = Leg {
        stops: vec![Stop { trigger: dec!(60000), terminal: false }],
        cohort: Some(november()),
        ..target_only.clone()
    };
    fixture.write(&pool, &[target_only.clone(), other]).await?;
    ensure!(
        fixture.read(&pool).await.map_err(|e| anyhow::anyhow!("{e}"))?.valuation.latent == expected
    );
    // Its own live low stop raises it.
    let fixture = Fixture::new(&pool).await?;
    let own = Leg {
        stops: vec![Stop { trigger: dec!(60000), terminal: false }],
        ..target_only
    };
    fixture.write(&pool, &[own]).await?;
    ensure!(
        fixture.read(&pool).await.map_err(|e| anyhow::anyhow!("{e}"))?.valuation.latent > expected
    );
    Ok(())
}

/// The current admission's entry is the one read: a stale admission's live
/// entry neither makes the leg in flight nor counts as its entry.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_entry_is_the_current_admissions(pool: PgPool) -> Result<()> {
    let fixture = Fixture::new(&pool).await?;
    fixture.write(&pool, &[Leg { stale_entry: true, ..settled() }]).await?;
    let book = fixture.read(&pool).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    ensure!(!book.valuation.legs[0].in_flight && book.valuation.latent == dec!(6.019254305888));
    // Only a stale admission's terminal entry: the current one is unsent.
    let fixture = Fixture::new(&pool).await?;
    fixture
        .write(&pool, &[Leg {
            entry: None,
            stale_entry: true,
            partition: None,
            stops: vec![],
            ..settled()
        }])
        .await?;
    let book = fixture.read(&pool).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    ensure!(book.valuation.legs[0].in_flight && book.valuation.latent == dec!(6.7521));
    Ok(())
}

/// An open leg proven never to have executed owes nothing; each missing
/// proof keeps its charge. A closed leg without a dust row refuses unless so
/// proven (8l-6d1's rule).
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn only_a_proven_never_executed_leg_drops_its_charge(pool: PgPool) -> Result<()> {
    let never = Leg {
        partition: None,
        stops: vec![],
        ..settled()
    };
    let fixture = Fixture::new(&pool).await?;
    fixture.write(&pool, std::slice::from_ref(&never)).await?;
    let book = fixture.read(&pool).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    ensure!(book.valuation.latent == Decimal::ZERO && !book.valuation.legs[0].in_flight);
    for unproven in [
        Leg {
            entry_executed: dec!(0.00000001),
            ..never.clone()
        },
        Leg { entry_fill: true, ..never.clone() },
        Leg { entry: Some(false), ..never.clone() },
        Leg { entry: None, ..never.clone() },
        Leg {
            stops: vec![Stop { trigger: dec!(65955.60), terminal: false }],
            ..never.clone()
        },
    ] {
        let fixture = Fixture::new(&pool).await?;
        fixture.write(&pool, &[unproven]).await?;
        let book = fixture.read(&pool).await.map_err(|e| anyhow::anyhow!("{e}"))?;
        ensure!(book.valuation.latent == dec!(6.7521), "{:?}", book.valuation.legs);
    }
    // Closed: proven never executed and without dust is fine; executed without
    // dust refuses.
    let fixture = Fixture::new(&pool).await?;
    fixture
        .write(&pool, &[Leg { closed: true, ..never.clone() }, pooled(dec!(0.1))])
        .await?;
    let book = fixture.read(&pool).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    ensure!(book.pools.len() == 1 && book.pools[0].w_pool == dec!(0.1));
    let fixture = Fixture::new(&pool).await?;
    fixture
        .write(&pool, &[Leg {
            closed: true,
            pooled: None,
            ..pooled(dec!(0.1))
        }])
        .await?;
    ensure!(fixture.read(&pool).await == Err(ValuationError::UnpooledClosed(1)));
    let fixture = Fixture::new(&pool).await?;
    fixture.write(&pool, &[Leg { closed: true, entry_fill: true, ..never }]).await?;
    ensure!(fixture.read(&pool).await == Err(ValuationError::UnpooledClosed(1)));
    Ok(())
}

/// `position_id` decides which orders are a leg's: another leg's terminal
/// entry carrying this leg's admission intent (schema-valid: an intent names
/// one order, and nothing ties an order's intent to its admission) is not this
/// leg's entry, and another leg's live order never breaks this leg's
/// never-executed proof.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn orders_belong_to_their_own_leg(pool: PgPool) -> Result<()> {
    // Partitioned, without its own entry: in flight (a), not settled (λ).
    let fixture = Fixture::new(&pool).await?;
    let orphan = Leg { entry: None, stops: vec![], ..settled() };
    let never = Leg {
        partition: None,
        entry: None,
        stops: vec![],
        ..settled()
    };
    let host = Leg {
        cohort: Some(november()),
        partition: None,
        entry: None,
        stops: vec![],
        ..settled()
    };
    let positions = fixture.write(&pool, &[orphan, never, host]).await?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    for borrowed in &positions[..2] {
        let intent: Uuid = sqlx::query_scalar(
            "SELECT admission_intent_id FROM balance_legs WHERE position_id = $1",
        )
        .bind(borrowed)
        .fetch_one(&mut *tx)
        .await?;
        fixture.order(&mut tx, positions[2], intent, None, true, Decimal::ZERO).await?;
    }
    tx.commit().await?;
    let book = fixture.read(&pool).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    let latent = |position: Uuid| {
        book.valuation
            .legs
            .iter()
            .find(|l| l.position_id == position)
            .and_then(|l| l.latent)
    };
    ensure!(latent(positions[0]) == Some(dec!(6.7521)), "{:?}", book.valuation.legs);
    ensure!(latent(positions[1]) == Some(dec!(6.7521)), "{:?}", book.valuation.legs);

    // A proven never-executed leg beside another leg's live stop owes nothing.
    let fixture = Fixture::new(&pool).await?;
    let proven = Leg {
        partition: None,
        stops: vec![],
        ..settled()
    };
    let neighbour = Leg { cohort: Some(november()), ..settled() };
    let positions = fixture.write(&pool, &[proven, neighbour]).await?;
    let book = fixture.read(&pool).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    let first = book.valuation.legs.iter().find(|l| l.position_id == positions[0]).unwrap();
    ensure!(first.latent == Some(Decimal::ZERO) && !first.in_flight, "{first:?}");
    Ok(())
}

/// A dust row on an open leg, an unfit pool, a read outside REPEATABLE READ,
/// an unknown venue and a missing mark each refuse.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn every_reader_refusal_is_no_answer(pool: PgPool) -> Result<()> {
    let fixture = Fixture::new(&pool).await?;
    fixture
        .write(&pool, &[Leg {
            pooled: Some(dec!(0.00000989)),
            ..settled()
        }])
        .await?;
    ensure!(fixture.read(&pool).await == Err(ValuationError::PooledOpen(1)));

    let fixture = Fixture::new(&pool).await?;
    fixture
        .write(&pool, &[
            pooled(dec!(4)),
            pooled(dec!(4.0000000000000000000000000001)),
        ])
        .await?;
    ensure!(fixture.read(&pool).await == Err(ValuationError::Unrepresentable));
    let fixture = Fixture::new(&pool).await?;
    fixture
        .write(&pool, &[pooled(dec!(4)), pooled(dec!(4.000000000000000000000000001))])
        .await?;
    let book = fixture.read(&pool).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    ensure!(book.pools[0].w_pool == dec!(8.000000000000000000000000001));

    let fixture = Fixture::new(&pool).await?;
    fixture.write(&pool, &[settled()]).await?;
    ensure!(matches!(
        fixture.read_in(&pool, "READ COMMITTED", &[(SYMBOL, MARK)]).await,
        Err(ValuationError::Snapshot(_))
    ));
    ensure!(matches!(
        fixture.read_in(&pool, "REPEATABLE READ", &[]).await,
        Err(ValuationError::Refused(ValuationRefusal::Leg(_, LegRefusal::NoMark)))
    ));
    let second = fixture.read_month(&pool, NaiveDate::from_ymd_opt(2026, 12, 2).unwrap()).await;
    ensure!(matches!(second, Err(ValuationError::Store(LedgerError::InvalidEvidence(_)))));
    let unknown = Fixture {
        tenant: Uuid::now_v7(),
        venue: fixture.venue,
        scope: fixture.scope.clone(),
    };
    ensure!(unknown.read(&pool).await == Err(ValuationError::Store(LedgerError::NoAccountingRow)));
    // An empty venue is an empty book, exactly zero.
    let empty = Fixture::new(&pool).await?;
    let book = empty.read(&pool).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    ensure!(
        book.valuation.latent == Decimal::ZERO
            && book.valuation.legs.is_empty()
            && book.pools.is_empty()
    );
    Ok(())
}

/// 64 open legs are valued; 65 refuse as the cap, never truncated.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn sixty_five_open_legs_refuse_as_cap(pool: PgPool) -> Result<()> {
    let fixture = Fixture::new(&pool).await?;
    fixture.write(&pool, &vec![settled(); 64]).await?;
    let book = fixture.read(&pool).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    ensure!(book.valuation.legs.len() == 64);
    ensure!(book.valuation.latent == dec!(64) * dec!(6.019254305888));
    fixture.write(&pool, &[settled()]).await?;
    ensure!(fixture.read(&pool).await == Err(ValuationError::Cap));
    // Nine live stops on one leg refuse; eight are priced.
    let fixture = Fixture::new(&pool).await?;
    let live = |n: usize| Leg {
        stops: vec![Stop { trigger: dec!(65955.60), terminal: false }; n],
        ..settled()
    };
    fixture.write(&pool, &[live(8)]).await?;
    ensure!(fixture.read(&pool).await.is_ok());
    let fixture = Fixture::new(&pool).await?;
    fixture.write(&pool, &[live(9)]).await?;
    ensure!(fixture.read(&pool).await == Err(ValuationError::Cap));
    // 65 pools refuse; 64 are returned.
    let fixture = Fixture::new(&pool).await?;
    let mut scopes = Vec::new();
    for _ in 0..64 {
        let scope = Fixture {
            scope: format!("value-{}", Uuid::now_v7()),
            ..Fixture::on(&pool, fixture.tenant, fixture.venue).await?
        };
        scope.write(&pool, &[pooled(dec!(0.1))]).await?;
        scopes.push(scope);
    }
    ensure!(fixture.read(&pool).await.map_err(|e| anyhow::anyhow!("{e}"))?.pools.len() == 64);
    fixture.write(&pool, &[pooled(dec!(0.1))]).await?;
    ensure!(fixture.read(&pool).await == Err(ValuationError::Cap));
    // Closed legs never count toward it.
    let fixture = Fixture::new(&pool).await?;
    fixture.write(&pool, &vec![pooled(dec!(0.00000989)); 100]).await?;
    fixture.write(&pool, &[settled()]).await?;
    let book = fixture.read(&pool).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    ensure!(book.valuation.legs.len() == 1 && book.pools[0].w_pool == dec!(0.000989));
    Ok(())
}

/// [AE] PLAN-r4 §7.2's cardinality (200 legs, 2,000 intents, 1,000 orders,
/// 10,000 fills; 8l-3's shared fixture, whose 100 open legs make every read
/// refuse as the cap after the statement's full work): exactly the one
/// statement per read by proxy trace, and the slowest of 21 reads within 1 s.
/// EXPLAIN (ANALYZE, BUFFERS) is printed.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_valuation_statement_stays_within_its_bound(pool: PgPool) -> Result<()> {
    let cash = CashBook::new(&pool).await?;
    let counts = bound_fixture(&pool, &cash).await?;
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
    let query = ValuationQuery {
        tenant_id: cash.tenant,
        venue: &venue,
        month: k(),
        marks: &[(SYMBOL, MARK)],
    };
    proxy.enable_exact_query_trace(32);
    let mut times = Vec::new();
    for _ in 0..21 {
        let started = Instant::now();
        let read = read_valuation(&mut tx, &query).await;
        times.push(started.elapsed());
        // 100 open legs: the statement does all its work, then the cap refuses.
        ensure!(read == Err(ValuationError::Cap), "{read:?}");
    }
    let trace = proxy.query_trace();
    ensure!(
        trace.len() == 21 && trace.iter().all(|sql| sql == VALUATION_FACTS),
        "one statement per read: {trace:?}"
    );
    tx.rollback().await?;
    times.sort();
    ensure!(times[20] < Duration::from_millis(1000), "slowest read {:?}", times[20]);
    let plan: Vec<String> =
        sqlx::query_scalar(&format!("EXPLAIN (ANALYZE, BUFFERS) {VALUATION_FACTS}"))
            .bind(cash.tenant)
            .bind(venue.as_str())
            .fetch_all(&pool)
            .await?;
    eprintln!(
        "VALUATION_BOUND median_us={} max_us={} counts={counts:?}\n{}",
        times[10].as_micros(),
        times[20].as_micros(),
        plan.join("\n")
    );
    Ok(())
}

/// [AE] The accepted book at its caps under concentrated orders: 64 open legs,
/// each with a filled terminal entry, 8 live stops and 150 terminal stops
/// (10,176 orders, 6,400 fills), beside 200 closed pooled legs in 64
/// pools. One statement per read by proxy trace, the slowest of 21 accepted
/// reads within 1 s, every leg valued.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_accepted_book_at_its_caps_stays_within_its_bound(pool: PgPool) -> Result<()> {
    let fixture = Fixture::new(&pool).await?;
    let (tenant, scope) = (fixture.tenant, fixture.scope.clone());
    sqlx::raw_sql(&format!("
        SET session_replication_role = replica;
        CREATE TEMP TABLE g AS SELECT n, gen_random_uuid() AS p, gen_random_uuid() AS a, n > 64 AS closed,
            CASE WHEN n > 64 THEN 'P' || (n % 64) ELSE '{SYMBOL}' END AS sym
            FROM generate_series(1,264) n;
        INSERT INTO balance_leg_admissions (entry_intent_id,position_id,tenant_id,venue_id,account_scope,symbol,decided_month,taker_bps,gap_bps,notional_margin_bps,min_notional,lot_step,fee_asset_policy,envelope_source,envelope_as_of,envelope_hash,planned_qty,requested_qty,reference_price,remainder_reserve,admission_charge,initial_trigger,created_at)
            SELECT a,p,'{tenant}','binance:spot','{scope}',sym,'2026-12-01',10,10,200,5,0.00001,'base','fixture rules','2026-12-01T00:00:00Z','fixture-hash',0.0001,0.00011,73284.01,0.00008,6.7521,65955.60,'2026-12-01T00:00:00Z' FROM g;
        INSERT INTO balance_legs (position_id,tenant_id,venue_id,account_scope,symbol,admission_intent_id,decided_month,cohort_month,target_trigger,gross_qty,acquisition_cost,base_commission,base_commission_final,executable_qty,consumed_cum,created_at,closed_at)
            SELECT p,'{tenant}','binance:spot','{scope}',sym,a,'2026-12-01','2026-12-01',65955.60,0.00011,8.0612411,0.00000011,true,0.0001,
                   CASE WHEN closed THEN 0.0001 ELSE 0 END,'2026-12-01T00:00:00Z',CASE WHEN closed THEN timestamptz '2026-12-20T00:00:00Z' END FROM g;
        INSERT INTO dust_ledger (position_id,tenant_id,venue_id,account_scope,symbol,entry_dust,write_off,pooled,close_at,last_fill_at)
            SELECT p,'{tenant}','binance:spot','{scope}',sym,0.00000989,0,0.00000989,'2026-12-20T00:00:00Z','2026-12-20T00:00:00Z' FROM g WHERE closed;
        CREATE TEMP TABLE o AS SELECT g.p, g.a, g.sym, k, (8000000000 + g.n * 1000 + k)::text AS id FROM g, generate_series(0,158) k WHERE NOT g.closed;
        INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,last_client_order_id,owner,intent_id,position_id,kind,side,order_type,orig_qty,stop_price,status,phase,executed_cum,fills_qty,last_checked_at,live_seen_at,terminal_seen_at)
            SELECT 'binance:spot','{scope}',sym,id,'{tenant}',id,id,'leg',CASE WHEN k = 0 THEN a ELSE gen_random_uuid() END,p,
                   CASE WHEN k = 0 THEN 'entry' ELSE 'stop' END,CASE WHEN k = 0 THEN 'BUY' ELSE 'SELL' END,'LIMIT',1,
                   CASE WHEN k > 0 THEN 65955.60 END,CASE WHEN k BETWEEN 1 AND 8 THEN 'NEW' ELSE 'CANCELED' END,
                   CASE WHEN k BETWEEN 1 AND 8 THEN 'live' ELSE 'terminal' END,CASE WHEN k = 0 THEN 0.00011 ELSE 0 END,
                   CASE WHEN k = 0 THEN 0.00011 ELSE 0 END,'2026-12-01T00:00:00Z','2026-12-01T00:00:00Z',
                   CASE WHEN k BETWEEN 1 AND 8 THEN NULL ELSE timestamptz '2026-12-02T00:00:00Z' END FROM o;
        INSERT INTO order_fills SELECT 'binance:spot','{scope}',o.sym,(o.id::bigint * 100 + t)::text,o.id,'{tenant}',73284.01,0.0000011,0.080612411,0.0000000011,'BTC','2026-12-01T00:00:00Z','2026-12-01T00:00:00Z'
            FROM o, generate_series(1,100) t WHERE o.k = 0;
        RESET session_replication_role;
        ANALYZE balance_legs, balance_leg_admissions, dust_ledger, venue_orders, order_fills;
    ")).execute(&pool).await?;
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM venue_orders),(SELECT count(*) FROM order_fills)",
    )
    .fetch_one(&pool)
    .await?;
    ensure!(counts.0 >= 10_000 && counts.1 >= 6_400, "{counts:?}");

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
    let query = ValuationQuery {
        tenant_id: tenant,
        venue: &venue,
        month: k(),
        marks: &[(SYMBOL, MARK)],
    };
    proxy.enable_exact_query_trace(32);
    let mut times = Vec::new();
    for _ in 0..21 {
        let started = Instant::now();
        let book = read_valuation(&mut tx, &query).await.map_err(|e| anyhow::anyhow!("{e}"))?;
        times.push(started.elapsed());
        ensure!(book.valuation.legs.len() == 64 && book.pools.len() == 64);
        ensure!(
            book.valuation.latent == dec!(64) * dec!(6.019254305888),
            "{}",
            book.valuation.latent
        );
    }
    let trace = proxy.query_trace();
    ensure!(
        trace.len() == 21 && trace.iter().all(|sql| sql == VALUATION_FACTS),
        "one statement per read: {trace:?}"
    );
    tx.rollback().await?;
    times.sort();
    ensure!(times[20] < Duration::from_millis(1000), "slowest read {:?}", times[20]);
    let plan: Vec<String> =
        sqlx::query_scalar(&format!("EXPLAIN (ANALYZE, BUFFERS) {VALUATION_FACTS}"))
            .bind(tenant)
            .bind(venue.as_str())
            .fetch_all(&pool)
            .await?;
    eprintln!(
        "VALUATION_ACCEPTED_BOUND median_us={} max_us={} counts={counts:?}\n{}",
        times[10].as_micros(),
        times[20].as_micros(),
        plan.join("\n")
    );
    Ok(())
}

fn squeezed(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The joins whose other key columns follow from `position_id` by the leg
/// foreign key keep the full key (the runtime killers above cover
/// `position_id` itself).
#[test]
fn valuation_facts_keep_their_scope_predicates() {
    let sql = squeezed(VALUATION_FACTS);
    let count = |predicate: &str| sql.matches(&squeezed(predicate)).count();
    let leg_order = "(o.position_id, o.tenant_id, o.venue_id, o.account_scope, o.symbol, o.owner) \
        = (l.position_id, l.tenant_id, l.venue_id, l.account_scope, l.symbol, 'leg')";
    assert_eq!(count(leg_order), 4, "{leg_order}");
    let dust = "(d.position_id, d.tenant_id, d.venue_id, d.account_scope, d.symbol) \
        = (l.position_id, l.tenant_id, l.venue_id, l.account_scope, l.symbol)";
    assert_eq!(count(dust), 2, "{dust}");
    let fills = "(t.venue_id, t.account_scope, t.symbol, t.exchange_order_id, t.tenant_id) \
        = (o.venue_id, o.account_scope, o.symbol, o.exchange_order_id, o.tenant_id)";
    assert_eq!(count(fills), 1, "{fills}");
    assert_eq!(count("WHERE (l.tenant_id, l.venue_id) = ($1, $2)"), 1);
    assert_eq!(count("o.kind = 'entry' AND o.intent_id = l.admission_intent_id"), 2);
    assert_eq!(count("a.entry_intent_id = b.admission_intent_id"), 1);
}

#[test]
fn valuation_facts_never_select_venue_times_or_lock() {
    let sql = VALUATION_FACTS.to_ascii_lowercase();
    for word in [
        "venue_time_ms",
        "venue_update_time_ms",
        "venue_transact_time_ms",
        "venue_working_time_ms",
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

#![cfg(all(test, feature = "postgres"))]
//! C-3a §1.4 proofs on PostgreSQL 16: a certified balance account's ordinary
//! tick, run directly on a non-trading Spot daemon (never started: nothing
//! here sends to a venue) with fixture boundary reads at fixed instants
//! around January 2027's B. Engine capital is observed on every tick,
//! whatever the tick's steps returned (T3), and follows a barrier release
//! with no publication (T3b); an inconclusive reset apply is never a
//! suspension and a restart reconciles it once (T5a); a landed apply whose
//! answer was lost is confirmed in its tick (T5b); the worst tick with an
//! order-set generation fits the inclusive bound of 15 (T7b). The certified
//! fixture is shared with the started daemon's tests
//! (`daemon_non_trading_pg_tests.rs`).
use std::time::Duration;

use anyhow::{anyhow, ensure, Result};
use chrono::{Months, NaiveDate, TimeDelta, TimeZone as _};
use robson_connectors::{binance::spot::BinanceSpotAdapter, binance_rest::BinanceRestClient};
use robson_exec::venue::VenueId;
use robson_testkit::db_proxy::{DbProxy, ProxyMode};
use sqlx::{postgres::PgPoolOptions, PgPool};
use tracing::instrument::WithSubscriber as _;
use uuid::Uuid;

use super::*;
use crate::{
    boundary::tick::tests::FixtureReads,
    operation_observation::probe::{JobObservation, Probe},
};

const SPOT: &str = VenueId::BINANCE_SPOT;

/// B of month `k`, its first instant.
pub(crate) fn b_of(k: NaiveDate) -> DateTime<Utc> {
    k.and_time(chrono::NaiveTime::MIN).and_utc()
}

/// The month before `k`, by its first day.
pub(crate) fn previous(k: NaiveDate) -> NaiveDate {
    k.checked_sub_months(Months::new(1)).expect("a previous month")
}

/// The cutover's `as_of`: noon on the 15th of the month before `k`.
pub(crate) fn cut_of(k: NaiveDate) -> DateTime<Utc> {
    b_of(previous(k)) + TimeDelta::days(14) + TimeDelta::hours(12)
}

fn january() -> NaiveDate {
    NaiveDate::from_ymd_opt(2027, 1, 1).unwrap()
}

/// `seconds` after January 2027's B.
fn at(seconds: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).single().unwrap() + TimeDelta::seconds(seconds)
}

/// A certified cutover of the month before `k` (8m's rows, as fixtures): the
/// venue's accounting row, a complete run bound to its account at the
/// default scope (mode `Certified`), its cutover anchor of quote 1805 at
/// [`cut_of`], the activation certified there at basis 0, the cutover
/// month's zero reset, and a clock sample; its epoch marked clean, so a
/// start on the tenant is clean. No snapshot row of `k`.
pub(crate) struct Certified {
    pub(crate) tenant: Uuid,
    pub(crate) sample: Uuid,
    pub(crate) anchor: Uuid,
}

pub(crate) async fn certified(pool: &PgPool, k: NaiveDate) -> Result<Certified> {
    let (tenant, epoch, sample) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    let (cutover, anchor) = (Uuid::now_v7(), Uuid::now_v7());
    let (month, cut) = (previous(k), cut_of(k));
    sqlx::query("SELECT create_event_log_partitions(3)").execute(pool).await?;
    sqlx::query(
        "INSERT INTO accounting_state (tenant_id,venue_id,budget_model) \
         VALUES ($1,$2,'net_from_start_non_expanding_v1')",
    )
    .bind(tenant)
    .bind(SPOT)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO process_epochs (epoch_id,tenant_id,binary_version) VALUES ($1,$2,'c3a-fixture')",
    )
    .bind(epoch)
    .bind(tenant)
    .execute(pool)
    .await?;
    sqlx::query(
        "UPDATE process_epochs SET clean_stop_at = now(), marker_version = 2 WHERE epoch_id = $1",
    )
    .bind(epoch)
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO clock_samples (sample_id,tenant_id,venue_id,process_epoch,clock_domain,send_wall_seconds,send_wall_nanoseconds,send_tick_before,send_tick_after,receive_wall_seconds,receive_wall_nanoseconds,receive_tick_before,receive_tick_after,server_ms,theta2_ns,r_low_ns,r_high_ns,u2_ns,numeric_verdict,numeric_failures,algorithm_version,recorded_at) VALUES ($1,$2,'binance:spot',$3,ROW('boottime',$4::uuid,0,0)::budget_clock_domain_v38,1794614400,0,0,0,1794614400,0,0,0,0,-3589228800000000000,0,0,3589228800200000000,'invalid',1,1,now())")
        .bind(sample).bind(tenant).bind(epoch).bind(Uuid::now_v7())
        .execute(pool).await?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    sqlx::query(include_str!("../../tests/fixtures/cutover_run.sql"))
        .bind(SPOT)
        .bind(tenant)
        .bind(cutover)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE venue_cutovers SET state = 'complete', completed_at = now(), observations = '{}', \
         account_scope = $2, month = $3, uid = '4242' WHERE cutover_id = $1",
    )
    .bind(cutover)
    .bind(robson_exec::order_journal::DEFAULT_ACCOUNT_SCOPE)
    .bind(month)
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO cash_anchors (anchor_id,tenant_id,venue_id,kind,cutover_id,quote,as_of,send_at,receive_at,u_ns,sample_id,epoch_id,interval_start,interval_end,depends_start,depends_end)
        VALUES ($1,$2,'binance:spot','cutover',$3,1805,$4,$4+interval '150 ms',$4+interval '350 ms',150000000,$5,$6,$4,$4+interval '500 ms',$4-interval '10 s',$4+interval '500 ms')")
        .bind(anchor).bind(tenant).bind(cutover).bind(cut).bind(sample).bind(epoch)
        .execute(&mut *tx).await?;
    sqlx::query(
        "INSERT INTO activation_bases (tenant_id, venue_id, cutover_id, month, previous_basis, \
         quote_total, basis, state, created_at, certified_at, as_of) \
         VALUES ($1, $2, $3, $4, 0, 1805, 0, 'certified', $5 - INTERVAL '1 hour', $5, $5)",
    )
    .bind(tenant)
    .bind(SPOT)
    .bind(cutover)
    .bind(month)
    .bind(cut)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO venue_accounts (venue_id, account_scope, tenant_id, uid, bound_at, cutover_id) \
         VALUES ($1, $2, $3, '4242', $4, $5)",
    )
    .bind(SPOT)
    .bind(robson_exec::order_journal::DEFAULT_ACCOUNT_SCOPE)
    .bind(tenant)
    .bind(cut)
    .bind(cutover)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO monthly_state (year, month, capital_base, monthly_budget_model, \
         boundary_reset_at) VALUES ($1, $2, 0, 'net_from_start_non_expanding_v1', $3)",
    )
    .bind(month.year())
    .bind(month.month() as i16)
    .bind(b_of(month))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Certified { tenant, sample, anchor })
}

impl Certified {
    /// Month `k` completed at revision 1 (8p-5's writes, as fixtures): no
    /// leg, quote_B 1805 on the cutover anchor, basis 1805, a zero digest.
    pub(crate) async fn complete(&self, pool: &PgPool, k: NaiveDate) -> Result<()> {
        let b = b_of(k);
        sqlx::query(
            "INSERT INTO boundary_snapshots (tenant_id, venue_id, month, as_of, state, revision, \
             reopen_count, pending_since) VALUES ($1, $2, $3, $4, 'pending', 0, 0, $4) \
             ON CONFLICT DO NOTHING",
        )
        .bind(self.tenant)
        .bind(SPOT)
        .bind(k)
        .bind(b)
        .execute(pool)
        .await?;
        sqlx::query("INSERT INTO boundary_snapshot_revisions (tenant_id,venue_id,month,revision,as_of,anchor_id,anchor_as_of,quote_b,mark_price,mark_kline_open_time,mark_kline_close_time,floor_total,downside_total,basis,carried_count,budget_model,completed_version,evidence_hash,d_fills,d_flows,d_legs,reason,reopen_seq,computed_at,computed_clock_sample_id,computed_clock_wall_delta_ms,computed_clock_mono_delta_ms,computed_clock_verdict)
            VALUES ($1,'binance:spot',$2,1,$3,$4,$5,1805,97000.5,$3-interval '60 s',$3-interval '1 ms',0,0,1805,0,'net_from_start_non_expanding_v1',1,repeat('0',64),0,0,0,'initial',NULL,$3+interval '2 minutes',$6,0,0,'valid')")
            .bind(self.tenant).bind(k).bind(b).bind(self.anchor).bind(cut_of(k)).bind(self.sample)
            .execute(pool).await?;
        sqlx::query(
            "UPDATE boundary_snapshots SET state = 'complete', revision = 1, effective_basis = 1805, \
             completed_at = $3 WHERE tenant_id = $1 AND month = $2",
        )
        .bind(self.tenant)
        .bind(k)
        .bind(b + TimeDelta::minutes(2))
        .execute(pool)
        .await?;
        Ok(())
    }
}

/// A non-trading Spot daemon of `tenant` on `pool`, never started: its
/// closed client has no venue to reach.
pub(crate) fn spot_daemon(pool: &PgPool, tenant: Uuid) -> Daemon<BinanceSpotAdapter, MemoryStore> {
    let client = Arc::new(BinanceRestClient::new("fixture-key".into(), "fixture-secret".into()));
    client.close_unbudgeted_sends();
    let venue = Arc::new(BinanceSpotAdapter::non_trading(Arc::clone(&client)).unwrap());
    let mut config = Config::test();
    config.projection.tenant_id = Some(tenant);
    Daemon::non_trading_spot(
        config,
        venue,
        Arc::new(StubTradeFeed::default()),
        Arc::new(robson_exec::StubOhlcv::default()),
        None,
        Arc::new(pool.clone()),
        client,
        None,
    )
    .unwrap()
}

fn pair() -> Symbol {
    Symbol::from_pair("BTCUSDT").unwrap()
}

type Poll = OrdinaryPoll<FixtureReads>;

fn poll(fixture: &Certified, at: DateTime<Utc>) -> Poll {
    OrdinaryPoll::new(FixtureReads::new(fixture.sample, at), &pair())
}

/// One ordinary tick at `now` (the reads' and the capital owner's clock),
/// observed: its result and every job root it opened.
async fn tick(
    daemon: &Daemon<BinanceSpotAdapter, MemoryStore>,
    poll: &Poll,
    now: DateTime<Utc>,
) -> (DaemonResult<bool>, Vec<JobObservation>) {
    poll.reads.set_at(now);
    daemon.position_manager.read().await.set_balance_clock(Some(now));
    let probe = Probe::new();
    let ticked = Box::pin(daemon.ordinary_tick(now, poll).with_subscriber(probe.dispatch())).await;
    let jobs = probe.take_jobs();
    probe.release();
    (ticked, jobs)
}

fn count(jobs: &[JobObservation], label: &str) -> usize {
    jobs.iter().filter(|job| job.0 == label).count()
}

fn root<'a>(jobs: &'a [JobObservation], label: &str) -> &'a JobObservation {
    jobs.iter()
        .find(|job| job.0 == label)
        .unwrap_or_else(|| panic!("no {label}: {jobs:?}"))
}

async fn resets(pool: &PgPool, tenant: Uuid) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM event_log WHERE tenant_id = $1 AND event_type = 'month_boundary_reset'",
    )
    .bind(tenant)
    .fetch_one(pool)
    .await?)
}

async fn events(pool: &PgPool, tenant: Uuid) -> Result<i64> {
    Ok(sqlx::query_scalar("SELECT count(*) FROM event_log WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(pool)
        .await?)
}

async fn suspensions(pool: &PgPool, tenant: Uuid) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM stream_suspensions WHERE tenant_id = $1")
            .bind(tenant)
            .fetch_one(pool)
            .await?,
    )
}

/// The month boundaries broadcast on `receiver` so far.
fn broadcasts(receiver: &mut crate::event_bus::EventReceiver) -> Vec<Decimal> {
    let mut bases = Vec::new();
    while let Some(event) = receiver.try_recv() {
        if let Ok(DaemonEvent::MonthBoundaryProcessed { capital_base, .. }) = event {
            bases.push(capital_base);
        }
    }
    bases
}

/// Run `statements` in one transaction under the replica role (fixture
/// writes past the writers' triggers), then bump the venue's version as the
/// writers do.
async fn bump(pool: &PgPool, tenant: Uuid, statements: &[&str]) -> Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    for statement in statements {
        let query = sqlx::query(statement);
        let query = if statement.contains("$1") {
            query.bind(tenant)
        } else {
            query
        };
        query.execute(&mut *tx).await?;
    }
    sqlx::query("UPDATE accounting_state SET version = version + 1 WHERE tenant_id = $1")
        .bind(tenant)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// T3: five ordinary ticks, each observing engine capital whatever its
/// steps returned: before B + 60 s (`NotDue`); K completed and its reset
/// appended (`ResetAppended`); `Reflected`; another writer's reset
/// (`Foreign`, an error); pending rows refused at their lock bound (an
/// error before the month's view). Exactly five `capital_observation`
/// operations, one per tick.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn engine_capital_is_observed_on_every_ordinary_tick(pool: PgPool) -> Result<()> {
    let fixture = certified(&pool, january()).await?;
    let daemon = spot_daemon(&pool, fixture.tenant);
    let poll = poll(&fixture, at(30));
    let mut observed = 0;

    let (not_due, jobs) = tick(&daemon, &poll, at(30)).await;
    ensure!(not_due.is_ok(), "{not_due:?}");
    ensure!(count(&jobs, "boundary_completion") == 0, "before B + 60 s: {jobs:?}");
    ensure!(resets(&pool, fixture.tenant).await? == 0);
    observed += count(&jobs, "capital_observation");

    let (appended, jobs) = tick(&daemon, &poll, at(90)).await;
    ensure!(appended.is_ok(), "{appended:?}");
    ensure!(root(&jobs, "boundary_completion").5 == 1, "{jobs:?}");
    ensure!(resets(&pool, fixture.tenant).await? == 1, "the reset appended");
    observed += count(&jobs, "capital_observation");

    let (reflected, jobs) = tick(&daemon, &poll, at(150)).await;
    ensure!(reflected.is_ok(), "{reflected:?}");
    ensure!(resets(&pool, fixture.tenant).await? == 1, "reflected, nothing appended");
    observed += count(&jobs, "capital_observation");

    bump(&pool, fixture.tenant, &[
        "UPDATE monthly_state SET capital_base = 12000 WHERE (year, month) = (2027, 1)",
    ])
    .await?;
    let (foreign, jobs) = tick(&daemon, &poll, at(210)).await;
    ensure!(foreign.is_err(), "another writer's reset: {foreign:?}");
    observed += count(&jobs, "capital_observation");

    let mut held = pool.begin().await?;
    sqlx::query("LOCK TABLE boundary_snapshots IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *held)
        .await?;
    let (refused, jobs) = tick(&daemon, &poll, at(270)).await;
    held.rollback().await?;
    ensure!(refused.is_err(), "the pending rows at their lock bound: {refused:?}");
    ensure!(count(&jobs, "boundary_publication") == 0, "skipped after the head: {jobs:?}");
    observed += count(&jobs, "capital_observation");

    ensure!(observed == 5, "one capital observation per tick: {observed}");
    Ok(())
}

/// T3b: January's reset applied by a tick (capital 1805); a barrier (an
/// unattributed fill) then keeps the month invalid, and the capital is set
/// aside; the next tick is `Reflected` and leaves it; once the barrier is
/// released, the next tick is `Reflected` with no new event, and engine
/// capital is the published basis again: synchronized by the tick itself.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn engine_capital_follows_a_barrier_release_without_publication_through_the_tick(
    pool: PgPool,
) -> Result<()> {
    let fixture = certified(&pool, january()).await?;
    let daemon = spot_daemon(&pool, fixture.tenant);
    let poll = poll(&fixture, at(90));
    let (appended, _) = tick(&daemon, &poll, at(90)).await;
    ensure!(appended.is_ok(), "{appended:?}");
    let manager = Arc::clone(&daemon.position_manager);
    let capital = || async { manager.read().await.engine_capital() };
    ensure!(capital().await == dec!(1805), "the published basis: {}", capital().await);
    let invalidation = Uuid::now_v7();
    let barred = format!(
        "INSERT INTO accounting_invalidations (invalidation_id, tenant_id, venue_id, month, reason, \
         evidence_key, account_scope, symbol, exchange_order_id, trade_id, trade_time) VALUES \
         ('{invalidation}', $1, 'binance:spot', '2027-01-01', 'unattributed_fill', 'k', 'x', \
         'BTCUSDT', '1', '1', '2027-01-01T00:02:00Z')"
    );
    bump(&pool, fixture.tenant, &[&barred]).await?;
    manager.read().await.update_engine_capital(dec!(1));
    let published = events(&pool, fixture.tenant).await?;

    let (held, _) = tick(&daemon, &poll, at(150)).await;
    ensure!(held.is_ok(), "{held:?}");
    ensure!(capital().await == dec!(1), "the barrier keeps the capital");

    let released =
        format!("DELETE FROM accounting_invalidations WHERE invalidation_id = '{invalidation}'");
    bump(&pool, fixture.tenant, &[&released]).await?;
    let mut receiver = daemon.event_bus.subscribe();
    let (reflected, jobs) = tick(&daemon, &poll, at(210)).await;
    ensure!(reflected.is_ok(), "{reflected:?}");
    ensure!(count(&jobs, "boundary_first_reset") == 0, "nothing appended: {jobs:?}");
    ensure!(events(&pool, fixture.tenant).await? == published, "no new event");
    ensure!(broadcasts(&mut receiver).is_empty(), "reconciled once, at the reset");
    ensure!(capital().await == dec!(1805), "synchronized by the tick: {}", capital().await);
    Ok(())
}

/// A pool on `pool`'s database through a fresh proxy.
async fn through_proxy(pool: &PgPool) -> Result<(DbProxy, PgPool)> {
    let options = pool.connect_options();
    let upstream = tokio::net::lookup_host((options.get_host(), options.get_port()))
        .await?
        .next()
        .ok_or_else(|| anyhow!("the fixture's address"))?;
    let proxy = DbProxy::start(upstream).await?;
    let url = robson_testkit::daemon_process::database_url_through(
        &std::env::var("DATABASE_URL")?,
        proxy.addr(),
        options.get_database().ok_or_else(|| anyhow!("the fixture's database"))?,
    )?;
    let proxied = PgPoolOptions::new()
        .max_connections(8)
        .test_before_acquire(false)
        .connect(&url)
        .await?;
    Ok((proxy, proxied))
}

/// T5a: daemon B's tick at 00:01:30 completes January and appends its
/// reset; the apply's write holds its `COMMIT` on the server (a deferred
/// trigger), and once that `COMMIT` is in flight the proxy swallows every
/// answer: the apply's acknowledgement and its confirmation view are both
/// lost. B's tick is an error naming the apply, records no suspension,
/// broadcasts nothing, and still observes capital. The apply landed. A
/// restart (daemon C, a fresh process state) finds the month `Reflected`
/// at its first tick: it clears the halt latched before B, broadcasts once
/// and its capital is the basis; its second tick broadcasts nothing.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn an_inconclusive_reset_apply_is_reconciled_by_the_restart(pool: PgPool) -> Result<()> {
    let fixture = certified(&pool, january()).await?;
    for sql in [
        "CREATE FUNCTION slow_commit() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN PERFORM pg_sleep(0.5); RETURN NULL; END $$",
        "CREATE CONSTRAINT TRIGGER slow_commit AFTER INSERT OR UPDATE ON monthly_state \
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION slow_commit()",
    ] {
        sqlx::query(sql).execute(&pool).await?;
    }
    let (proxy, proxied) = through_proxy(&pool).await?;
    let b_daemon = spot_daemon(&proxied, fixture.tenant);
    let b_poll = poll(&fixture, at(90));
    let mut b_events = b_daemon.event_bus.subscribe();
    let lose_answers = async {
        loop {
            let sleeping: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE wait_event = 'PgSleep')",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if sleeping {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        proxy.set_mode(ProxyMode::Blackhole);
    };
    let ((), (inconclusive, jobs)) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(lose_answers, tick(&b_daemon, &b_poll, at(90)))
    })
    .await?;
    proxy.set_mode(ProxyMode::Pass);
    let inconclusive = format!("{:?}", inconclusive.expect_err("an inconclusive apply"));
    ensure!(inconclusive.contains("applying the month's first reset"), "{inconclusive}");
    ensure!(
        suspensions(&pool, fixture.tenant).await? == 0,
        "no suspension on an uncertain apply"
    );
    ensure!(
        !b_daemon.position_manager.read().await.shared_event_streams().any_suspended(),
        "no suspension in memory on an uncertain apply"
    );
    ensure!(broadcasts(&mut b_events).is_empty(), "no broadcast from B");
    ensure!(count(&jobs, "capital_observation") == 1, "B observed capital: {jobs:?}");
    let landed: Option<Decimal> = sqlx::query_scalar(
        "SELECT capital_base FROM monthly_state WHERE (year, month) = (2027, 1) \
         AND boundary_reset_at IS NOT NULL",
    )
    .fetch_optional(&pool)
    .await?;
    ensure!(landed == Some(dec!(1805)), "the apply landed: {landed:?}");

    let c_daemon = spot_daemon(&pool, fixture.tenant);
    let c_poll = poll(&fixture, at(150));
    let breaker = c_daemon.position_manager.read().await.circuit_breaker();
    breaker.latch_for_test(Some(at(-3600))).await;
    ensure!(breaker.blocks_new_entries().await);
    let mut c_events = c_daemon.event_bus.subscribe();
    let (first, _) = tick(&c_daemon, &c_poll, at(150)).await;
    ensure!(first.is_ok(), "{first:?}");
    ensure!(!breaker.blocks_new_entries().await, "the halt latched before B cleared");
    ensure!(broadcasts(&mut c_events) == [dec!(1805)], "one broadcast");
    let capital = c_daemon.position_manager.read().await.engine_capital();
    ensure!(capital == dec!(1805), "{capital}");
    let (second, _) = tick(&c_daemon, &c_poll, at(210)).await;
    ensure!(second.is_ok(), "{second:?}");
    ensure!(broadcasts(&mut c_events).is_empty(), "reconciled once per process");
    ensure!(resets(&pool, fixture.tenant).await? == 1);
    Ok(())
}

/// T5b: the apply's `COMMIT` lands and its answer is lost; the confirmation
/// view, answered, binds the stored event to its projection: the tick is
/// `Ok` (`ResetAppended`), broadcasts once, and its publication root scores
/// 4: the view, the nested append and apply, and the confirmation.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_landed_reset_apply_is_confirmed_in_its_tick(pool: PgPool) -> Result<()> {
    let fixture = certified(&pool, january()).await?;
    fixture.complete(&pool, january()).await?;
    let (proxy, proxied) = through_proxy(&pool).await?;
    let daemon = spot_daemon(&proxied, fixture.tenant);
    let poll = poll(&fixture, at(90));
    let mut receiver = daemon.event_bus.subscribe();
    proxy.set_mode(ProxyMode::DropCommitAckOf("INSERT INTO monthly_state"));
    let (confirmed, jobs) = tick(&daemon, &poll, at(90)).await;
    ensure!(confirmed.is_ok(), "{confirmed:?}");
    ensure!(proxy.stats().commit_acks_dropped == 1 && proxy.mode() == ProxyMode::Pass);
    ensure!(broadcasts(&mut receiver) == [dec!(1805)], "one broadcast from B");
    let publication = root(&jobs, "boundary_publication");
    ensure!(
        *publication == ("boundary_publication", [2, 0, 0, 0], 4, false, false, 1),
        "the view and the confirmation, with the append and the apply: {jobs:?}"
    );
    ensure!(suspensions(&pool, fixture.tenant).await? == 0);
    Ok(())
}

/// T7b: the worst ordinary tick with an order-set generation installed (each
/// bumping write adds its CAS): January owed at B + 90 s, its first tick:
/// the tick 10 own statements and 13 scored, completion 13 statements and
/// 14 scored, the mark one HTTP submission (2), the publication its view
/// with the nested append and apply (3); none above 15.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_worst_tick_with_a_generation(pool: PgPool) -> Result<()> {
    use crate::spot_order_set_store::JournalGeneration;
    let fixture = certified(&pool, january()).await?;
    let daemon = spot_daemon(&pool, fixture.tenant);
    let accounting = daemon
        .position_manager
        .read()
        .await
        .balance_accounting()
        .ok_or_else(|| anyhow!("a balance account"))?;
    let start = crate::process_epoch::start_epoch(&pool, fixture.tenant, "c3a-measure")
        .await
        .map_err(|e| anyhow!("{e}"))?;
    let generation = JournalGeneration {
        tenant_id: fixture.tenant,
        account_scope: accounting.account_scope.clone(),
        generation_id: Uuid::now_v7(),
        process_epoch: start.epoch.epoch_id,
        source_audit_id: Uuid::now_v7(),
    };
    sqlx::query(
        "INSERT INTO spot_order_set_generation (tenant_id, venue_id, account_scope, \
         generation_id, process_epoch, source_audit_id, accounting_version, \
         position_hints_complete) VALUES ($1, $2, $3, $4, $5, $6, 0, true)",
    )
    .bind(fixture.tenant)
    .bind(SPOT)
    .bind(&generation.account_scope)
    .bind(generation.generation_id)
    .bind(generation.process_epoch)
    .bind(generation.source_audit_id)
    .execute(&pool)
    .await?;
    accounting.generation.publish(generation);
    let poll = poll(&fixture, at(90));
    let (worst, jobs) = tick(&daemon, &poll, at(90)).await;
    ensure!(worst.is_ok(), "{worst:?}");
    let own = |job: &JobObservation| job.1.iter().sum::<u64>();
    let tick_root = root(&jobs, "boundary_tick");
    let completion = root(&jobs, "boundary_completion");
    let publication = root(&jobs, "boundary_publication");
    eprintln!("C-3a measured with a generation: {jobs:?}");
    ensure!((own(tick_root), tick_root.2) == (10, 13), "{jobs:?}");
    ensure!((own(completion), completion.2) == (13, 14), "{jobs:?}");
    ensure!(*root(&jobs, "boundary_mark") == ("boundary_mark", [0, 0, 0, 0], 2, false, false, 1));
    ensure!((own(publication), publication.2) == (1, 3), "{jobs:?}");
    ensure!(jobs.iter().all(|job| !job.3 && job.2 <= 15 && job.5 == 1), "{jobs:?}");
    Ok(())
}

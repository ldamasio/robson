#![cfg(all(test, feature = "postgres"))]
//! PS-1: the non-trading Spot start kind on the daemon (PLAN-r4 §6.1, §6.2,
//! §6.9): the constructor's refusals, its epoch with F seeded, and the
//! unchanged refusal of a Spot daemon built without a start kind. PS-6: the
//! start composes its budget, TIME owner and reads on that epoch, hands the
//! stop its owner, refuses whole on a refused bootstrap, and sends nothing
//! before its first scheduled cycle. 8m-6: its mode read labels the refusal
//! before the owner, and a binding that binds no mode refuses the start
//! before it. The cases that start it run only with
//! crash-points, on a loopback client: none can reach a real venue.

use std::sync::Arc;

use robson_connectors::{
    binance::{spot::BinanceSpotAdapter, usdm::BinanceExchangeAdapter},
    binance_rest::BinanceRestClient,
};
use robson_exec::{gate::ReadOnlyReason, StubOhlcv, StubTradeFeed};
use sqlx::{postgres::PgPoolOptions, PgPool};
use uuid::Uuid;

use crate::{Config, Daemon, DaemonError};

fn config(tenant: Option<Uuid>) -> Config {
    let mut config = Config::test();
    config.projection.tenant_id = tenant;
    config
}

/// A pool that is never connected: construction must not need one.
fn unconnected() -> Arc<PgPool> {
    Arc::new(PgPoolOptions::new().connect_lazy("postgres://robson@127.0.0.1:9/none").unwrap())
}

fn client() -> Arc<BinanceRestClient> {
    Arc::new(BinanceRestClient::new("fixture-key".into(), "fixture-secret".into()))
}

fn spot(
    tenant: Option<Uuid>,
    pool: Arc<PgPool>,
    client: Arc<BinanceRestClient>,
    venue: Arc<BinanceSpotAdapter>,
) -> crate::DaemonResult<Daemon<BinanceSpotAdapter, robson_store::MemoryStore>> {
    Daemon::non_trading_spot(
        config(tenant),
        venue,
        Arc::new(StubTradeFeed::default()),
        Arc::new(StubOhlcv::default()),
        None,
        pool,
        client,
        None,
    )
}

fn refused<T>(built: crate::DaemonResult<T>) -> bool {
    matches!(built, Err(DaemonError::Config(reason)) if reason.starts_with("A non-trading start needs"))
}

/// Only `binance:spot`, with a tenant and a closed client, starts non-trading;
/// its gate refuses every mutation from construction. USD-M, a missing tenant
/// and an open client are refused, nothing built.
#[tokio::test]
async fn only_binance_spot_starts_non_trading() {
    let closed = client();
    let venue = Arc::new(BinanceSpotAdapter::non_trading(Arc::clone(&closed)).unwrap());
    let tenant = Some(Uuid::now_v7());
    let daemon = spot(tenant, unconnected(), Arc::clone(&closed), Arc::clone(&venue)).unwrap();
    assert_eq!(daemon.order_journal.gate().read_only(), Some(ReadOnlyReason::NonTrading));
    assert!(daemon.order_journal.gate().epoch().is_none());

    assert!(refused(spot(None, unconnected(), Arc::clone(&closed), Arc::clone(&venue))));
    assert!(refused(spot(tenant, unconnected(), client(), venue)));
    let usdm = client();
    usdm.close_unbudgeted_sends();
    let futures = Daemon::non_trading_spot(
        config(tenant),
        Arc::new(BinanceExchangeAdapter::new(Arc::clone(&usdm))),
        Arc::new(StubTradeFeed::default()),
        Arc::new(StubOhlcv::default()),
        None,
        unconnected(),
        usdm,
        None,
    );
    assert!(refused(futures));
}

/// A Spot daemon built the ordinary way (today's `main`) still refuses before
/// any epoch: no start kind, no start, nothing written.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_spot_daemon_without_a_start_kind_still_refuses(pool: PgPool) {
    let tenant = Uuid::now_v7();
    for client in [client(), {
        let closed = client();
        closed.close_unbudgeted_sends();
        closed
    }] {
        let daemon = Daemon::with_venue_and_recovery(
            config(Some(tenant)),
            Arc::new(BinanceSpotAdapter::new(client).unwrap()),
            Arc::new(StubTradeFeed::default()),
            Arc::new(StubOhlcv::default()),
            None,
            Some(Arc::new(pool.clone())),
        );
        assert!(daemon.order_journal.gate().read_only().is_none());
        let started = Box::pin(daemon.run_until(crate::stop::StopRequest::default())).await;
        assert!(
            matches!(&started, Err(DaemonError::Config(reason))
                if reason == "Spot startup requires a supervised journal"),
            "{started:?}"
        );
    }
    let epochs: i64 = sqlx::query_scalar("SELECT count(*) FROM process_epochs WHERE tenant_id=$1")
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(epochs, 0, "no epoch without a start kind");
}

/// PS-6: the non-trading start run on PG16 with a loopback client. Every
/// start here is unclean, so its budget holds every request and its owner's
/// first cycle until start + 120 s: no case waits that long, and each checks
/// its listener took no connection.
#[cfg(feature = "crash-points")]
mod composed {
    use std::time::Duration;

    use robson_exec::gate::IncidentReason;
    use tokio::{net::TcpListener, time::Instant};

    use super::*;
    use crate::{
        stop::{run_stop_with_clock, MarkerWrite, StopRequest, StopResult, StopTimings},
        venue_budget::BudgetError,
        venue_clock_http::TimeError,
        venue_clock_owner::reads::SpotReads,
        DaemonResult,
    };

    /// A non-trading daemon of `tenant` on `pool`, its closed client bound to
    /// `listener`.
    fn on_loopback(
        listener: &TcpListener,
        pool: &PgPool,
        tenant: Uuid,
    ) -> Daemon<BinanceSpotAdapter, robson_store::MemoryStore> {
        let closed = Arc::new(BinanceRestClient::with_harness_base_url(
            format!("http://{}", listener.local_addr().unwrap()),
            "fixture-key".into(),
            "fixture-secret".into(),
        ));
        let venue = Arc::new(BinanceSpotAdapter::non_trading(Arc::clone(&closed)).unwrap());
        spot(Some(tenant), Arc::new(pool.clone()), closed, venue).unwrap()
    }

    async fn sent_nothing(listener: &TcpListener) -> bool {
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    }

    async fn count(pool: &PgPool, sql: &str, tenant: Uuid) -> i64 {
        sqlx::query_scalar(sql).bind(tenant).fetch_one(pool).await.unwrap()
    }

    const EPOCHS: &str = "SELECT count(*) FROM process_epochs WHERE tenant_id=$1";
    const MARKED: &str = "SELECT count(clean_stop_at) FROM process_epochs WHERE tenant_id=$1";
    const BUDGET_EPOCHS: &str = "SELECT count(*) FROM budget_epochs b \
         JOIN process_epochs p ON p.epoch_id = b.process_epoch WHERE p.tenant_id=$1";
    const SAMPLES: &str = "SELECT count(*) FROM clock_samples c \
         JOIN process_epochs p ON p.epoch_id = c.process_epoch WHERE p.tenant_id=$1";

    type Published = tokio::sync::watch::Receiver<Option<SpotReads>>;

    /// Drive `run` until its start publishes its reads (the daemon's own
    /// event once its whole composition is in, never a poll or a sleep), and
    /// poll it once more to see it still running: those reads.
    async fn composed<F>(run: &mut F, published: &mut Published) -> SpotReads
    where
        F: std::future::Future<Output = DaemonResult<()>> + Unpin,
    {
        let reads = tokio::select! {
            started = &mut *run => panic!("the start ended before its stop: {started:?}"),
            seen = published.wait_for(Option::is_some) => seen.expect("the daemon is alive").clone(),
        };
        tokio::select! {
            biased;
            started = &mut *run => panic!("the start ended before its stop: {started:?}"),
            () = std::future::ready(()) => {},
        }
        reads.expect("published")
    }

    /// [`composed`], then the stop asked: the run's result and the reads it
    /// published, which the stop withdrew.
    async fn stop_once_composed<F>(
        run: &mut F,
        stop: &StopRequest,
        published: &mut Published,
    ) -> (DaemonResult<()>, SpotReads)
    where
        F: std::future::Future<Output = DaemonResult<()>> + Unpin,
    {
        let reads = composed(run, published).await;
        stop.ask();
        let started = run.await;
        assert!(published.borrow().is_none(), "the stop withdrew the reads");
        (started, reads)
    }

    /// A non-trading start inserts its epoch, seeds the gate and F from it,
    /// writes that epoch's budget row and runs its TIME owner until the stop,
    /// which joins it. Each start is unclean, the first for want of a
    /// predecessor and the second for its unmarked one: `unclean_start` is
    /// open and the fence closed, so the stop leaves the epoch unmarked, and
    /// every mutation is refused, labelled cutover by 8m-6's mode read (no
    /// run). Nothing is sent, no sample stored.
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn a_non_trading_start_runs_its_owner_until_the_stop(pool: PgPool) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let tenant = Uuid::now_v7();
        for (start, why) in [(1_i64, "no_predecessor"), (2, "no_marker")] {
            let daemon = on_loopback(&listener, &pool, tenant);
            let journal = Arc::clone(&daemon.order_journal);
            let mut published = daemon.spot_reads_published();
            assert!(daemon.spot_reads().is_none(), "no reads before the start");
            let stop = StopRequest::default();
            let mut run = Box::pin(daemon.run_until(stop.clone()));
            let (started, _) = stop_once_composed(&mut run, &stop, &mut published).await;
            assert!(started.is_ok(), "{started:?}");
            let marked = count(&pool, MARKED, tenant).await;
            assert_eq!((count(&pool, EPOCHS, tenant).await, marked), (start, 0), "unmarked");
            assert_eq!(count(&pool, BUDGET_EPOCHS, tenant).await, start, "one budget epoch each");
            let gate = journal.gate();
            assert_eq!(gate.epoch().and_then(|view| view.unclean_reason), Some(why));
            assert_eq!(gate.read_only(), Some(ReadOnlyReason::Cutover));
            let unclean =
                gate.open_incidents().iter().any(|i| i.reason == IncidentReason::UncleanStart);
            assert!(unclean && gate.fenced(), "start {start}");
            assert!(gate.mutation("POST /api/v3/order").is_err());
        }
        assert_eq!(count(&pool, SAMPLES, tenant).await, 0, "no TIME sample");
        assert!(sent_nothing(&listener).await, "a non-trading start sent nothing");
    }

    /// The start's preparation, alone: it hands back the epoch's marker, the
    /// spawned TIME owner's closing and the reads together, never part of
    /// them. The reads are on the start's budget (an unclean start's holds
    /// every request), and the stop joins the owner before its final checks.
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn a_non_trading_preparation_hands_over_its_owner_and_reads(pool: PgPool) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let tenant = Uuid::now_v7();
        let daemon = on_loopback(&listener, &pool, tenant);
        let journal = Arc::clone(&daemon.order_journal);
        let prepared = daemon
            .prepare_start(&journal, &crate::stop::StopRequest::default())
            .await
            .unwrap();
        let (Some(marker), Some(clock), Some(reads)) =
            (prepared.marker, prepared.clock, prepared.reads)
        else {
            panic!("a partial attachment");
        };
        assert_eq!(count(&pool, BUDGET_EPOCHS, tenant).await, 1);
        let read = reads.rules(Instant::now() + Duration::from_secs(1)).await;
        assert!(matches!(read, Err(TimeError::Budget(BudgetError::Deferred))), "{read:?}");
        let report = run_stop_with_clock(
            &journal,
            Instant::now(),
            || {},
            Some(&*marker),
            Some(&*clock),
            StopTimings::default(),
        )
        .await;
        let ended = (report.result, report.marker);
        assert_eq!(ended, (StopResult::IncidentOpen, MarkerWrite::NotAttempted));
        drop(reads);
        assert_eq!(count(&pool, MARKED, tenant).await, 0);
        assert!(sent_nothing(&listener).await, "nothing sent");
    }

    /// A refused bootstrap (a stored `unresolved` pause) refuses the whole
    /// start: its epoch is in, unmarked, but no budget epoch, no owner and
    /// nothing sent.
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn a_refused_bootstrap_refuses_the_whole_start(pool: PgPool) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let tenant = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO venue_pauses(tenant_id,venue_id,status,code,pause_state,observation_id,
                 original_domain,observed_tick,duration_ns,restoration_domain,restoration_anchor,
                 deadline_tick,until_at,recorded_at)
             VALUES ($1,'binance:spot',429,NULL,'unresolved',$2,
                 NULL,NULL,NULL,NULL,NULL,NULL,NULL,now())",
        )
        .bind(tenant)
        .bind(Uuid::now_v7())
        .execute(&pool)
        .await
        .unwrap();
        let daemon = on_loopback(&listener, &pool, tenant);
        let started = Box::pin(daemon.run_until(StopRequest::default())).await;
        assert!(
            matches!(&started, Err(DaemonError::Config(reason))
                if reason == "Spot non-trading budget refused: Deferred"),
            "{started:?}"
        );
        assert_eq!(
            (count(&pool, EPOCHS, tenant).await, count(&pool, MARKED, tenant).await),
            (1, 0)
        );
        assert_eq!(count(&pool, BUDGET_EPOCHS, tenant).await, 0, "no budget epoch");
        assert!(sent_nothing(&listener).await, "nothing sent");
    }

    /// `tenant`'s accounting row and one cutover run of `state` at `scope`,
    /// its venue account bound to it when complete (migrations 55 and 56).
    async fn certificate(pool: &PgPool, tenant: Uuid, scope: &str, complete: bool) -> Uuid {
        let run = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO accounting_state (tenant_id,venue_id,budget_model) \
             VALUES ($1,'binance:spot','net_from_start_non_expanding_v1')",
        )
        .bind(tenant)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO venue_cutovers (cutover_id,tenant_id,venue_id,account_scope,state,month,\
             uid,report,report_hash,generation,generation_hash,v1,budget_model,previous_basis,\
             quote_total,basis,command_id,epoch_id,created_at) VALUES ($1,$2,'binance:spot',$3,\
             'pending',DATE '2026-12-01','4242','{}',repeat('0',64),'{\"schema_version\": 1}',\
             repeat('0',64),0,'net_from_start_non_expanding_v1',0,0,0,gen_random_uuid(),\
             gen_random_uuid(),TIMESTAMPTZ '2026-12-10T11:00:00Z')",
        )
        .bind(run)
        .bind(tenant)
        .bind(scope)
        .execute(pool)
        .await
        .unwrap();
        if complete {
            sqlx::query(
                "UPDATE venue_cutovers SET state='complete',completed_at=now(),observations='{}' \
                 WHERE cutover_id=$1",
            )
            .bind(run)
            .execute(pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO venue_accounts (venue_id,account_scope,tenant_id,uid,bound_at,\
                 cutover_id) VALUES ('binance:spot',$1,$2,'4242',now(),$3)",
            )
            .bind(scope)
            .bind(tenant)
            .bind(run)
            .execute(pool)
            .await
            .unwrap();
        }
        run
    }

    /// 8m-6, §6.9 step 1: the mode read labels the refusal on the committed
    /// epoch and before the owner. A pending run stays cutover; a complete
    /// run bound to its account labels pre-activation before step 5. Either
    /// way every mutation is refused and nothing is sent.
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn the_mode_read_labels_the_refusal_before_the_owner(pool: PgPool) {
        use robson_exec::gate::MutationRefused;

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        for (state, complete, reason) in [
            ("pending", false, ReadOnlyReason::Cutover),
            ("complete", true, ReadOnlyReason::PreActivation),
        ] {
            let tenant = Uuid::now_v7();
            certificate(&pool, tenant, "operated", complete).await;
            let daemon = on_loopback(&listener, &pool, tenant);
            let journal = Arc::clone(&daemon.order_journal);
            let prepared = daemon
                .prepare_start(&journal, &crate::stop::StopRequest::default())
                .await
                .unwrap();
            assert_eq!(journal.gate().read_only(), Some(reason), "{state}");
            let refused = journal.gate().mutation("POST /api/v3/order").err();
            assert_eq!(refused, Some(MutationRefused::ReadOnly(reason)), "{state}");
            let report = run_stop_with_clock(
                &journal,
                Instant::now(),
                || {},
                prepared.marker.as_deref(),
                prepared.clock.as_deref(),
                StopTimings::default(),
            )
            .await;
            assert_eq!(report.marker, MarkerWrite::NotAttempted, "{state}: unclean");
            drop(prepared.reads);
        }
        assert!(sent_nothing(&listener).await, "nothing sent");
    }

    /// A stored binding that binds no mode (a complete run and its account at
    /// another scope) refuses the start after its epoch and before its
    /// owner: the refusal keeps its `NonTrading` label, no budget epoch is
    /// written, so no sampler ever runs, and nothing is sent.
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn a_broken_binding_refuses_before_the_owner(pool: PgPool) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let tenant = Uuid::now_v7();
        certificate(&pool, tenant, "elsewhere", true).await;
        let daemon = on_loopback(&listener, &pool, tenant);
        let journal = Arc::clone(&daemon.order_journal);
        let published = daemon.spot_reads_published();
        let started = Box::pin(daemon.run_until(StopRequest::default())).await;
        assert!(
            matches!(&started, Err(DaemonError::Config(reason))
                if reason == "Spot mode refused: the mode read binds no mode: \
                    the complete cutover run certifies another account scope"),
            "{started:?}"
        );
        assert_eq!(journal.gate().read_only(), Some(ReadOnlyReason::NonTrading));
        assert!(journal.gate().epoch().is_some(), "refused on its epoch");
        assert_eq!(
            (count(&pool, EPOCHS, tenant).await, count(&pool, MARKED, tenant).await),
            (1, 0)
        );
        assert_eq!(count(&pool, BUDGET_EPOCHS, tenant).await, 0, "no owner");
        assert!(published.borrow().is_none(), "no reads published");
        assert!(sent_nothing(&listener).await, "nothing sent");
    }

    /// 5a: a non-trading start's epoch is a balance account's (8l-3b's
    /// `start_balance_epoch` behind PS-1's seam). Its transaction takes the
    /// tenant's accounting rows first, so while another transaction holds
    /// them the start waits on exactly that statement and inserts no epoch;
    /// once they are released it inserts its epoch, composes and runs until
    /// its stop.
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn a_non_trading_start_takes_the_accounting_rows_before_its_epoch(pool: PgPool) {
        let tenant = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO accounting_state (tenant_id, venue_id, budget_model) \
             VALUES ($1, 'binance:spot', 'net_from_start_non_expanding_v1')",
        )
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
        let mut held = pool.begin().await.unwrap();
        let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *held)
            .await
            .unwrap();
        let rows = crate::balance_accounting::ACCOUNTING_ROWS;
        sqlx::query(rows).bind(tenant).fetch_all(&mut *held).await.unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let daemon = on_loopback(&listener, &pool, tenant);
        let mut published = daemon.spot_reads_published();
        let stop = StopRequest::default();
        let mut start = Box::pin(daemon.run_until(stop.clone()));
        // The start's backend waits behind the holder on the accounting rows'
        // statement: an ordinary epoch never runs it, and nothing else on this
        // start's path does.
        let waits = async {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let waiters: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity \
                     WHERE $1 = ANY(pg_blocking_pids(pid)) AND query = $2",
                )
                .bind(holder)
                .bind(rows)
                .fetch_one(&pool)
                .await
                .unwrap();
                if waiters == 1 {
                    break;
                }
                assert!(Instant::now() < deadline, "the start never waited on the accounting rows");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            started = &mut start => panic!("the start ended while the rows were held: {started:?}"),
            () = waits => {},
        }
        assert_eq!(count(&pool, EPOCHS, tenant).await, 0, "no epoch while the rows are held");
        held.rollback().await.unwrap();
        let (started, _) = stop_once_composed(&mut start, &stop, &mut published).await;
        assert!(started.is_ok(), "{started:?}");
        assert_eq!(count(&pool, BUDGET_EPOCHS, tenant).await, 1, "its budget epoch");
        assert_eq!(count(&pool, EPOCHS, tenant).await, 1, "its epoch once the rows are free");
        assert!(sent_nothing(&listener).await, "nothing sent");
    }

    /// The stop owns the start's one clock closing, which joins its reads:
    /// while the start runs, its published reads are on its budget (an
    /// unclean start's holds every request); once the stop has its result
    /// they are withdrawn, and a clone kept past it is refused as closing by
    /// the slots the join closed. Nothing is sent.
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn a_non_trading_start_owns_its_clock_closing(pool: PgPool) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let tenant = Uuid::now_v7();
        let daemon = on_loopback(&listener, &pool, tenant);
        let mut published = daemon.spot_reads_published();
        let stop = StopRequest::default();
        let mut run = Box::pin(daemon.run_until(stop.clone()));
        let reads = composed(&mut run, &mut published).await;
        let read = reads.rules(Instant::now() + Duration::from_secs(1)).await;
        assert!(matches!(read, Err(TimeError::Budget(BudgetError::Deferred))), "{read:?}");
        let (started, _) = stop_once_composed(&mut run, &stop, &mut published).await;
        assert!(started.is_ok(), "{started:?}");
        let late = reads.rules(Instant::now() + Duration::from_secs(1)).await;
        assert_eq!(late.err(), Some(TimeError::Closing));
        assert!(sent_nothing(&listener).await, "nothing sent");
    }

    /// Until 8m-6 replaces it with a balance account's startup order, the
    /// legacy startup phase fails closed on a non-trading daemon (PLAN §6.3,
    /// §8 PS-6): run under its permit on a composed start, it ends in an
    /// error with nothing sent. A non-trading run never enters it.
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn the_legacy_startup_fails_closed_on_a_non_trading_daemon(pool: PgPool) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let tenant = Uuid::now_v7();
        let daemon = on_loopback(&listener, &pool, tenant);
        let journal = Arc::clone(&daemon.order_journal);
        let prepared = daemon
            .prepare_start(&journal, &crate::stop::StopRequest::default())
            .await
            .unwrap();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let permit = journal.acquire(robson_exec::gate::OperationKind::Startup);
        let permit = permit.unwrap_or_else(|refusal| panic!("no startup permit: {refusal}"));
        let started = permit.run(daemon.start_up(&shutdown)).await;
        assert!(started.is_err(), "the legacy startup passed: {started:?}");
        let clock = prepared.clock.expect("its clock closing");
        let report = run_stop_with_clock(
            &journal,
            Instant::now(),
            || {},
            prepared.marker.as_deref(),
            Some(&*clock),
            StopTimings::default(),
        )
        .await;
        assert_eq!(report.marker, MarkerWrite::NotAttempted);
        drop(prepared.reads);
        assert!(sent_nothing(&listener).await, "nothing sent");
    }

    // ---- C-3a: the boundary poll on a non-trading start ----

    use chrono::{Datelike as _, NaiveDate, Utc};
    use rust_decimal::Decimal;
    use tracing::instrument::WithSubscriber as _;

    use crate::{
        daemon::ordinary_tick_tests::certified,
        operation_observation::probe::{JobObservation, Probe},
    };

    /// The current real month, by its first day.
    fn current() -> NaiveDate {
        let now = Utc::now();
        NaiveDate::from_ymd_opt(now.year(), now.month(), 1).unwrap()
    }

    fn month_stream(k: NaiveDate) -> String {
        format!("system:month_boundary:{:04}-{:02}", k.year(), k.month())
    }

    /// A clean predecessor epoch of `tenant` (a fixture row, marked), so its
    /// next start is clean.
    async fn clean_predecessor(pool: &PgPool, tenant: Uuid) {
        let epoch = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO process_epochs (epoch_id,tenant_id,binary_version) \
             VALUES ($1,$2,'c3a-fixture')",
        )
        .bind(epoch)
        .bind(tenant)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE process_epochs SET clean_stop_at = now(), marker_version = 2 \
             WHERE epoch_id = $1",
        )
        .bind(epoch)
        .execute(pool)
        .await
        .unwrap();
    }

    /// The latest epoch's clean-stop marker version.
    async fn marker(pool: &PgPool, tenant: Uuid) -> Option<i16> {
        sqlx::query_scalar(
            "SELECT marker_version FROM process_epochs WHERE tenant_id = $1 \
             ORDER BY epoch_seq DESC LIMIT 1",
        )
        .bind(tenant)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// Until some session waits for a lock on `table`.
    async fn waited_on(pool: &PgPool, table: &str) {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE relation = $1::regclass AND NOT granted)",
            )
            .bind(table)
            .fetch_one(pool)
            .await
            .unwrap();
            if waiting {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn roots(jobs: &[JobObservation], label: &str) -> usize {
        jobs.iter().filter(|job| job.0 == label).count()
    }

    /// The labels of the poll's roots: the tick and everything nested in it.
    const POLL_ROOTS: [&str; 9] = [
        "boundary_tick",
        "boundary_zero_reset",
        "boundary_apply",
        "boundary_first_reset",
        "capital_observation",
        "boundary_recal",
        "boundary_recal_apply",
        "boundary_completion",
        "boundary_publication",
    ];

    /// C-3a T1 (§1.1): a certified tenant's start, its durable suspensions
    /// held by another transaction, waits on their load with the current
    /// month's pending row already committed, no budget epoch (so no owner and
    /// no venue request), nothing sent and no reads published, so no API;
    /// released, it composes and runs until its stop.
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn the_non_trading_start_writes_pending_rows_and_loads_suspensions_before_its_owner(
        pool: PgPool,
    ) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let k = current();
        let fixture = certified(&pool, k).await.unwrap();
        let daemon = on_loopback(&listener, &pool, fixture.tenant);
        let mut published = daemon.spot_reads_published();
        // The journal's readiness reads the suspensions' table before the
        // epoch: the start is first held at its epoch's accounting rows, so
        // the table is locked only once that read is done.
        let mut rows = pool.begin().await.unwrap();
        let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *rows)
            .await
            .unwrap();
        let accounting_rows = crate::balance_accounting::ACCOUNTING_ROWS;
        sqlx::query(accounting_rows)
            .bind(fixture.tenant)
            .fetch_all(&mut *rows)
            .await
            .unwrap();
        let stop = StopRequest::default();
        let mut run = Box::pin(daemon.run_until(stop.clone()));
        let blocked = async {
            loop {
                let waiters: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
                )
                .bind(holder)
                .fetch_one(&pool)
                .await
                .unwrap();
                if waiters > 0 {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            started = &mut run => panic!("the start passed its held accounting rows: {started:?}"),
            waited = tokio::time::timeout(Duration::from_secs(20), blocked) => {
                waited.expect("the start waits on its epoch's accounting rows");
            },
        }
        let mut held = pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE stream_suspensions IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *held)
            .await
            .unwrap();
        rows.rollback().await.unwrap();
        tokio::select! {
            started = &mut run => panic!("the start passed its held suspensions: {started:?}"),
            waited = tokio::time::timeout(Duration::from_secs(20), waited_on(&pool, "stream_suspensions")) => {
                waited.expect("the start waits on its suspensions");
            },
        }
        let pending: Vec<(NaiveDate, String)> = sqlx::query_as(
            "SELECT month, state FROM boundary_snapshots WHERE tenant_id = $1 ORDER BY month",
        )
        .bind(fixture.tenant)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(pending, [(k, "pending".to_string())], "B's pending row is committed first");
        assert_eq!(count(&pool, BUDGET_EPOCHS, fixture.tenant).await, 0, "no owner yet");
        assert!(published.borrow().is_none(), "no reads, so no API");
        assert!(sent_nothing(&listener).await, "no venue request");
        held.rollback().await.unwrap();
        let (started, _) = stop_once_composed(&mut run, &stop, &mut published).await;
        assert!(started.is_ok(), "{started:?}");
        assert_eq!(count(&pool, BUDGET_EPOCHS, fixture.tenant).await, 1);
    }

    /// C-3a T2 (§1.1): an open durable suspension of the current month's
    /// stream, from another process, is loaded before the first tick: its
    /// publication refuses locally, before its view, so no first reset
    /// operation runs; the month moves nothing; the tick still observes
    /// capital once, which stays (the month is invalid).
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn durable_suspensions_stop_the_first_publication(pool: PgPool) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let k = current();
        let fixture = certified(&pool, k).await.unwrap();
        fixture.complete(&pool, k).await.unwrap();
        let stream = month_stream(k);
        sqlx::query(
            "INSERT INTO stream_suspensions (suspension_id, tenant_id, stream_key, stream_kind, \
             month, error, suspended_at) VALUES ($1, $2, $3, 'system', $4, 'another process', now())",
        )
        .bind(Uuid::now_v7())
        .bind(fixture.tenant)
        .bind(&stream)
        .bind(k)
        .execute(&pool)
        .await
        .unwrap();
        let daemon = on_loopback(&listener, &pool, fixture.tenant);
        let manager = Arc::clone(&daemon.position_manager);
        let streams = manager.read().await.shared_event_streams();
        let capital = manager.read().await.engine_capital();
        let events: i64 =
            count(&pool, "SELECT count(*) FROM event_log WHERE tenant_id=$1", fixture.tenant).await;
        let probe = Probe::new();
        let stop = StopRequest::default();
        let task = tokio::spawn(Box::pin(
            daemon.run_until(stop.clone()).with_subscriber(probe.dispatch()),
        ));
        let mut jobs = Vec::new();
        tokio::time::timeout(Duration::from_secs(30), async {
            while roots(&jobs, "capital_observation") == 0 {
                jobs.extend(probe.take_jobs());
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the first tick observes capital");
        stop.ask();
        task.await.unwrap().unwrap();
        jobs.extend(probe.take_jobs());
        probe.release();
        assert!(streams.is_suspended(&stream), "loaded before the first publication");
        assert_eq!(roots(&jobs, "boundary_first_reset"), 0, "{jobs:?}");
        assert_eq!(roots(&jobs, "capital_observation"), 1, "{jobs:?}");
        assert_eq!(
            count(&pool, "SELECT count(*) FROM event_log WHERE tenant_id=$1", fixture.tenant).await,
            events
        );
        let reset: Option<chrono::DateTime<Utc>> = sqlx::query_scalar(
            "SELECT boundary_reset_at FROM monthly_state WHERE (year, month) = ($1, $2)",
        )
        .bind(k.year())
        .bind(k.month() as i16)
        .fetch_optional(&pool)
        .await
        .unwrap()
        .flatten();
        assert!(reset.is_none(), "the month moved nothing");
        assert_eq!(manager.read().await.engine_capital(), capital, "the month is invalid");
        assert!(sent_nothing(&listener).await);
    }

    /// C-3a T6 (§1.3): a cutover-mode start's poll writes the uncertified
    /// month's reset at 0 once, under the month's command id; a second start
    /// appends nothing; the month satisfies C9c's clause (a landed reset, a
    /// zero month peak, the latest reset's base); and no ordinary step runs.
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn cutover_mode_resets_the_uncertified_month_to_zero_once(pool: PgPool) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let tenant = Uuid::now_v7();
        clean_predecessor(&pool, tenant).await;
        let k = current();
        let mut jobs = Vec::new();
        for start in 0..2 {
            let daemon = on_loopback(&listener, &pool, tenant);
            let checked = Arc::clone(&daemon.last_month_check);
            let probe = Probe::new();
            let stop = StopRequest::default();
            let run = daemon.run_until(stop.clone()).with_subscriber(probe.dispatch());
            let task = tokio::spawn(Box::pin(run));
            tokio::time::timeout(Duration::from_secs(30), async {
                while *checked.read().await != (k.year(), k.month()) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("start {start}: the cutover tick never completed"));
            stop.ask();
            task.await.unwrap().unwrap();
            jobs.extend(probe.take_jobs());
            probe.release();
        }
        let command = crate::boundary::reset_command_id(
            robson_exec::venue::VenueId::BINANCE_SPOT,
            k.year(),
            k.month(),
        );
        let resets: Vec<(Decimal, Option<Uuid>)> = sqlx::query_as(
            "SELECT (payload->>'capital_base')::numeric, command_id FROM event_log \
             WHERE tenant_id = $1 AND event_type = 'month_boundary_reset'",
        )
        .bind(tenant)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(resets, [(Decimal::ZERO, Some(command))], "one reset at 0, once");
        let c9c: bool = sqlx::query_scalar(
            "SELECT m.boundary_reset_at IS NOT NULL AND m.month_peak_net = 0 \
             AND m.capital_base = (SELECT (payload->>'capital_base')::numeric FROM event_log \
             WHERE tenant_id = $1 AND command_id = $4) \
             FROM monthly_state m WHERE (m.year, m.month) = ($2, $3)",
        )
        .bind(tenant)
        .bind(k.year())
        .bind(k.month() as i16)
        .bind(command)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(c9c, "C9c's clause holds");
        for ordinary in [
            "capital_observation",
            "boundary_completion",
            "boundary_publication",
        ] {
            assert_eq!(roots(&jobs, ordinary), 0, "{ordinary} in cutover mode: {jobs:?}");
        }
        assert_eq!(roots(&jobs, "boundary_zero_reset"), 1, "due once: {jobs:?}");
        assert_eq!(roots(&jobs, "boundary_apply"), 1, "applied once: {jobs:?}");
        assert!(sent_nothing(&listener).await);
    }

    /// C-3a T8a (§1.2): a suspension the poll enqueues after its loop exits
    /// and before its retirement is in the stop's final flush. While the
    /// poll is held there the gate is Closing, the epoch unmarked and no
    /// suspension row written; once released, the row is durable, written by
    /// the final flush. Its `stream_suspended` occurrence latches the
    /// journal, so the stop marks nothing: the late enqueue is never lost
    /// behind a clean marker.
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn a_late_poll_enqueue_is_flushed_before_the_marker(pool: PgPool) {
        use robson_exec::{gate::Phase, order_journal::StreamSuspensionRow};
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let tenant = Uuid::now_v7();
        clean_predecessor(&pool, tenant).await;
        let k = current();
        let mut daemon = on_loopback(&listener, &pool, tenant);
        let journal = Arc::clone(&daemon.order_journal);
        let (reached, release) =
            (Arc::new(tokio::sync::Notify::new()), Arc::new(tokio::sync::Notify::new()));
        let (reaching, releasing, enqueuing) =
            (Arc::clone(&reached), Arc::clone(&release), Arc::clone(&journal));
        let stream = month_stream(k);
        daemon.poll_seams.after_loop = Some(Box::new(move || {
            let (reaching, releasing, enqueuing) =
                (Arc::clone(&reaching), Arc::clone(&releasing), Arc::clone(&enqueuing));
            let stream = stream.clone();
            Box::pin(async move {
                reaching.notify_one();
                releasing.notified().await;
                // What a tick's definite apply failure does.
                enqueuing.record_suspension(StreamSuspensionRow {
                    suspension_id: Uuid::now_v7(),
                    stream_key: stream,
                    stream_kind: "system",
                    failed_seq: None,
                    month: Some(k),
                    error: "C-3a late enqueue".to_string(),
                    epoch_id: None,
                    suspended_at: Utc::now(),
                });
            })
        }));
        let mut published = daemon.spot_reads_published();
        let stop = StopRequest::default();
        let task = tokio::spawn(Box::pin(daemon.run_until(stop.clone())));
        published.wait_for(Option::is_some).await.unwrap();
        stop.ask();
        tokio::time::timeout(Duration::from_secs(10), reached.notified())
            .await
            .expect("the poll's loop exited");
        let rows = "SELECT count(*) FROM stream_suspensions WHERE tenant_id=$1";
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(journal.gate().phase(), Phase::Closing);
        assert_eq!(marker(&pool, tenant).await, None, "no marker while the poll is held");
        assert_eq!(count(&pool, rows, tenant).await, 0, "nothing flushed yet");
        assert!(!task.is_finished(), "the stop waits for the poll's retirement");
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(30), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(count(&pool, rows, tenant).await, 1, "the late enqueue is durable");
        assert_eq!(marker(&pool, tenant).await, None, "its occurrence keeps the epoch unmarked");
        assert!(journal.latch_set());
    }

    /// C-3a T8b (§1.2): a stop while the tick's pending-rows `INSERT` waits on
    /// a lock the test holds, inside its own transaction: that backend is
    /// gone within 500 ms (its connection retired raw, the transaction
    /// rolled back, the version unmoved), no poll operation is attempted
    /// after the stop is asked (no observation either), and the stop is
    /// clean within its deadline: the final flush and the marker run.
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn a_stop_mid_sql_retires_the_poll_before_the_marker(pool: PgPool) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let k = current();
        let fixture = certified(&pool, k).await.unwrap();
        let mut daemon = on_loopback(&listener, &pool, fixture.tenant);
        daemon.poll_seams.interval = Some(Duration::from_secs(1));
        let mut published = daemon.spot_reads_published();
        let probe = Probe::new();
        let stop = StopRequest::default();
        let run = daemon.run_until(stop.clone()).with_subscriber(probe.dispatch());
        let task = tokio::spawn(Box::pin(run));
        published.wait_for(Option::is_some).await.unwrap();
        let mut held = pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE boundary_snapshots IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *held)
            .await
            .unwrap();
        let waiting = "SELECT pid FROM pg_stat_activity WHERE wait_event_type = 'Lock' \
             AND query LIKE 'INSERT INTO public.boundary_snapshots%'";
        let pid: i32 = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(pid) = sqlx::query_scalar(waiting).fetch_optional(&pool).await.unwrap()
                {
                    return pid;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the next tick waits on its pending rows");
        let version = "SELECT version FROM accounting_state WHERE tenant_id=$1";
        let before = count(&pool, version, fixture.tenant).await;
        let _ = probe.take_events();
        let asked = Instant::now();
        stop.ask();
        let alive = "SELECT count(*) FROM pg_stat_activity WHERE pid = $1";
        loop {
            let live: i64 = sqlx::query_scalar(alive).bind(pid).fetch_one(&pool).await.unwrap();
            if live == 0 {
                break;
            }
            assert!(
                asked.elapsed() < Duration::from_millis(500),
                "backend {pid} outlived the stop"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let stopped = tokio::time::timeout(Duration::from_secs(25), task).await;
        let after = probe.take_events();
        probe.release();
        held.rollback().await.unwrap();
        stopped.expect("within the stop's deadline").unwrap().unwrap();
        let poll_work: Vec<_> =
            after.iter().filter(|(owner, _)| POLL_ROOTS.contains(owner)).collect();
        assert!(poll_work.is_empty(), "poll work after the stop was asked: {poll_work:?}");
        assert_eq!(
            count(&pool, version, fixture.tenant).await,
            before,
            "rolled back by the server"
        );
        assert_eq!(marker(&pool, fixture.tenant).await, Some(2), "the clean stop's marker");
        assert!(sent_nothing(&listener).await);
    }

    /// C-3a T8c (§1.2): a stop asked while the API starts (here by the API
    /// itself, its port taken) comes before the poll's registration, which
    /// is refused: no tick runs, and the stop marks the epoch at once.
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn a_stop_before_registration_runs_no_tick(pool: PgPool) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let tenant = Uuid::now_v7();
        clean_predecessor(&pool, tenant).await;
        let closed = Arc::new(BinanceRestClient::with_harness_base_url(
            format!("http://{}", listener.local_addr().unwrap()),
            "fixture-key".into(),
            "fixture-secret".into(),
        ));
        let venue = Arc::new(BinanceSpotAdapter::non_trading(Arc::clone(&closed)).unwrap());
        let mut config = config(Some(tenant));
        config.api.host = "127.0.0.1".to_string();
        config.api.port = taken.local_addr().unwrap().port();
        let daemon = Daemon::non_trading_spot(
            config,
            venue,
            Arc::new(StubTradeFeed::default()),
            Arc::new(StubOhlcv::default()),
            None,
            Arc::new(pool.clone()),
            closed,
            None,
        )
        .unwrap();
        let probe = Probe::new();
        let began = Instant::now();
        let run = daemon.run_until(StopRequest::default()).with_subscriber(probe.dispatch());
        tokio::time::timeout(Duration::from_secs(10), Box::pin(run))
            .await
            .unwrap()
            .unwrap();
        let jobs = probe.take_jobs();
        probe.release();
        assert!(began.elapsed() < Duration::from_secs(5), "marked promptly");
        assert_eq!(jobs.len(), 1, "only the start's pending rows: {jobs:?}");
        assert_eq!(jobs[0].0, "boundary_tick");
        assert_eq!(marker(&pool, tenant).await, Some(2));
        assert!(sent_nothing(&listener).await);
        drop(taken);
    }
}

/// An actual daemon on loopback and its mounted certificate. All Binance
/// reads use the local fixture, and the operator test JWT verifies with its
/// local fixture key. No factory caller or trading mode is installed.
#[cfg(feature = "crash-points")]
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_running_daemon_serves_cutover_and_stops_with_one_certificate(
    pool: PgPool,
) -> anyhow::Result<()> {
    Box::pin(rehearse_running_cutover_daemon(pool)).await
}

#[cfg(feature = "crash-points")]
async fn rehearse_running_cutover_daemon(pool: PgPool) -> anyhow::Result<()> {
    use std::time::Duration;

    use anyhow::{ensure, Context as _};
    use rust_decimal::Decimal;
    use serde_json::{json, Value};
    use tokio::time::Instant;

    use crate::{
        api::tests::{test_google_auth_config, verified_cutover_test_token},
        cutover_certificate::{CutoverEvidence, STOP_CAUSE},
        cutover_report::{tests::green, VenueFacts},
        cutover_tx::{rehearse_daemon_first_boundary, seed_daemon_rehearsal},
        stop::StopRequest,
        venue_clock_http::TimeError,
        venue_clock_owner::reads::{CutoverRuntimeVenue, ReadReceipt, SpotReads},
    };

    struct Evidence {
        facts: VenueFacts,
        reads: SpotReads,
    }

    #[async_trait::async_trait]
    impl CutoverEvidence for Evidence {
        async fn venue(&self) -> VenueFacts {
            self.facts.clone()
        }

        async fn account(&self, deadline: Instant) -> Result<ReadReceipt, TimeError> {
            self.reads.account_observation(deadline).await
        }

        fn still_holds(&self, receipt: &ReadReceipt) -> Result<(), TimeError> {
            self.reads.still_holds(receipt)
        }
    }

    let tenant = seed_daemon_rehearsal(&pool).await?;
    let mut facts = green().1;
    let report_account = facts.account.as_mut().map_err(|e| anyhow::anyhow!("{e}"))?;
    let uid = report_account.uid.clone();
    let quote = Decimal::from(1805);
    let (_, held) = report_account
        .holdings
        .iter_mut()
        .find(|(asset, _)| asset == "USDT")
        .context("the fixture's quote asset")?;
    held.free = quote;
    let fake = CutoverRuntimeVenue::start(uid.parse()?, quote).await;
    let client = fake.client();
    let venue = Arc::new(BinanceSpotAdapter::non_trading(Arc::clone(&client))?);
    let mut config = config(Some(tenant));
    config.api.host = "127.0.0.1".to_string();
    config.api.port = 0;
    config.market_data.symbols = vec!["BTCUSDT".to_string()];
    let mut daemon = Daemon::non_trading_spot(
        config,
        venue,
        Arc::new(StubTradeFeed::default()),
        Arc::new(StubOhlcv::default()),
        None,
        Arc::new(pool.clone()),
        client,
        None,
    )?
    .with_cutover_evidence(Arc::new(move |reads, _, _, _| {
        Arc::new(Evidence { facts: facts.clone(), reads })
    }));
    let (bound, mut listening) = tokio::sync::watch::channel(None);
    daemon.cutover_test_api = Some((test_google_auth_config(), bound));
    let journal = Arc::clone(&daemon.order_journal);
    let stop = StopRequest::default();
    let task = tokio::spawn(Box::pin(daemon.run_until(stop.clone())));
    let addr = *tokio::time::timeout(Duration::from_secs(8), listening.wait_for(Option::is_some))
        .await??;
    let addr = addr.context("the actual daemon API listener")?;
    ensure!(addr.ip().is_loopback());
    let http = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(25)).build()?;
    let base = format!("http://{addr}");
    let report_url = format!("{base}/venue/cutover");
    ensure!(http.get(&report_url).send().await?.status() == 401);
    let forbidden = http
        .post(format!("{base}/positions"))
        .bearer_auth(verified_cutover_test_token())
        .body("invalid json")
        .send()
        .await?;
    ensure!(forbidden.status() == 409);
    ensure!(forbidden.json::<Value>().await?["error"] == "cutover_mode");

    let report: Value = http
        .get(&report_url)
        .bearer_auth(verified_cutover_test_token())
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(report["passed"] == true && report["state"] == "no_certificate", "{report}");
    ensure!(journal.gate().read_only() == Some(ReadOnlyReason::Cutover));

    // Wait for the production startup budget's first allowed TIME, observing
    // the real owner on the fake venue. The grant and deadlines are unchanged.
    tokio::time::timeout(Duration::from_secs(75), async {
        while !fake.observed_time() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await?;
    let done: Value = http
        .post(format!("{base}/venue/cutover/certify"))
        .bearer_auth(verified_cutover_test_token())
        .json(&json!({"report_hash":report["report"]["hash"]}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(done["outcome"] == "complete", "{done}");
    ensure!(stop.cause() == STOP_CAUSE);
    tokio::time::timeout(Duration::from_secs(25), task).await???;

    let result: (i64, i64, i64) = sqlx::query_as(
        "SELECT
            (SELECT count(*) FROM public.venue_cutovers c WHERE c.tenant_id = $1 AND c.state = 'complete'),
            (SELECT count(*) FROM public.activation_bases b WHERE b.tenant_id = $1 AND b.state = 'certified' AND b.basis = 0),
            (SELECT count(*) FROM public.process_epochs p WHERE p.tenant_id = $1 AND p.marker_version = 2
                AND p.epoch_seq = (SELECT max(epoch_seq) FROM public.process_epochs WHERE tenant_id = $1))",
    )
    .bind(tenant)
    .fetch_one(&pool)
    .await?;
    ensure!(result == (1, 1, 1), "{result:?}");
    ensure!(journal.gate().read_only() == Some(ReadOnlyReason::Cutover));
    fake.verify_and_stop().await;
    rehearse_daemon_first_boundary(&pool, tenant, &uid, quote).await
}

/// C-1b (C1b-DESIGN-r5 §4 T4-T6): the daemon built by the sealed
/// `VenueFactory::spot_selection`, its certificate on the production evidence
/// over a loopback venue (the harness venue a `crash-points` factory takes),
/// in process so the operator's verified test identity reaches its API.
#[cfg(feature = "crash-points")]
mod production_evidence {
    use std::{
        sync::atomic::{AtomicUsize, Ordering::SeqCst},
        time::Duration,
    };

    use anyhow::{ensure, Context as _, Result};
    use serde_json::{json, Value};
    use tokio::{task::JoinHandle, time::Instant};

    use super::*;
    use crate::{
        api::tests::{test_google_auth_config, verified_cutover_test_token},
        config::VenueSelection,
        cutover_certificate::STOP_CAUSE,
        cutover_tx::seed_daemon_rehearsal,
        stop::StopRequest,
        venue::{observers, SpotDaemon, VenueFactory},
        venue_clock_owner::reads::CertificateVenue,
        DaemonResult,
    };

    const FAPI: &str = "/fapi/v2/positionRisk";

    /// The sealed selection's daemon of `tenant` on `pool`, its Spot client
    /// and C6's recipe on the loopback venue at `url`.
    fn selected(pool: &PgPool, tenant: Uuid, url: &str) -> SpotDaemon {
        let mut config = config(Some(tenant));
        config.venue = VenueSelection::BinanceSpot;
        config.binance.api_key = Some(CertificateVenue::KEY.into());
        config.binance.api_secret = Some(CertificateVenue::SECRET.into());
        config.market_data.symbols = vec!["BTCUSDT".to_string()];
        let pool = Arc::new(pool.clone());
        observers::with_harness(url, || VenueFactory::spot_selection(config, pool))
            .expect("the sealed selection builds the non-trading daemon")
    }

    struct Running {
        task: JoinHandle<DaemonResult<()>>,
        stop: StopRequest,
        journal: Arc<robson_exec::order_journal::OrderJournal>,
        base: String,
        http: reqwest::Client,
    }

    async fn run(mut daemon: SpotDaemon) -> Result<Running> {
        let (bound, mut listening) = tokio::sync::watch::channel(None);
        daemon.cutover_test_api = Some((test_google_auth_config(), bound));
        let journal = Arc::clone(&daemon.order_journal);
        let stop = StopRequest::default();
        let task = tokio::spawn(Box::pin(daemon.run_until(stop.clone())));
        let addr =
            *tokio::time::timeout(Duration::from_secs(8), listening.wait_for(Option::is_some))
                .await??;
        let addr = addr.context("the daemon's API listener")?;
        ensure!(addr.ip().is_loopback());
        let http =
            reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(30)).build()?;
        Ok(Running {
            task,
            stop,
            journal,
            base: format!("http://{addr}"),
            http,
        })
    }

    impl Running {
        async fn report(&self) -> Result<reqwest::Response> {
            let url = format!("{}/venue/cutover", self.base);
            Ok(self.http.get(url).bearer_auth(verified_cutover_test_token()).send().await?)
        }

        async fn certify(&self, hash: &Value) -> Result<reqwest::Response> {
            let url = format!("{}/venue/cutover/certify", self.base);
            let body = json!({ "report_hash": hash });
            let post = self.http.post(url).bearer_auth(verified_cutover_test_token()).json(&body);
            Ok(post.send().await?)
        }

        /// The first green report once the start's first TIME sample is in
        /// (start + 61 s on a clean start).
        async fn green(&self, fake: &CertificateVenue) -> Result<Value> {
            tokio::time::timeout(Duration::from_secs(75), async {
                while !fake.observed_time() {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await?;
            for _ in 0..10 {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let report: Value = self.report().await?.error_for_status()?.json().await?;
                if report["passed"] == true {
                    return Ok(report);
                }
            }
            anyhow::bail!("no green report on the production evidence")
        }

        /// The clean stop's result, within the stop's deadline and a margin.
        async fn stopped(self) -> Result<()> {
            Ok(tokio::time::timeout(Duration::from_secs(30), self.task).await???)
        }
    }

    /// One `(state, venue account bound, activation state)` per run of the
    /// tenant, and the accounting row's version.
    async fn runs(pool: &PgPool, tenant: Uuid) -> Result<Vec<(String, bool, Option<String>)>> {
        Ok(sqlx::query_as(
            "SELECT r.state,
                    EXISTS (SELECT 1 FROM venue_accounts a WHERE a.cutover_id = r.cutover_id),
                    (SELECT b.state FROM activation_bases b WHERE b.cutover_id = r.cutover_id)
             FROM venue_cutovers r WHERE r.tenant_id = $1",
        )
        .bind(tenant)
        .fetch_all(pool)
        .await?)
    }

    /// A complete run, bound to its account, its activation certified.
    fn complete() -> (String, bool, Option<String>) {
        ("complete".to_string(), true, Some("certified".to_string()))
    }

    async fn accounting_version(pool: &PgPool, tenant: Uuid) -> Result<Option<i64>> {
        Ok(sqlx::query_scalar("SELECT version FROM accounting_state WHERE tenant_id = $1")
            .bind(tenant)
            .fetch_optional(pool)
            .await?)
    }

    /// The tenant's latest epoch's clean-stop marker version.
    async fn marker(pool: &PgPool, tenant: Uuid) -> Result<Option<i16>> {
        Ok(sqlx::query_scalar(
            "SELECT marker_version FROM process_epochs WHERE tenant_id = $1
             ORDER BY epoch_seq DESC LIMIT 1",
        )
        .bind(tenant)
        .fetch_one(pool)
        .await?)
    }

    /// Every USD-M read carried the configured key and a valid signature, and
    /// everything the daemon sent was served.
    fn usdm_on_the_configured_key(fake: &CertificateVenue) -> Result<usize> {
        let requests = fake.requests();
        let usdm: Vec<_> = requests.iter().filter(|(path, _)| path.starts_with("/fapi/")).collect();
        ensure!(usdm.iter().all(|(_, signed)| *signed == Some(true)), "{usdm:?}");
        ensure!(fake.unserved() == 0, "{requests:?}");
        Ok(usdm.len())
    }

    /// T4: the composed path. The factory builds no USD-M client; the
    /// cutover-mode start's builder does, once. Its report is green on the
    /// production evidence, certify completes and the daemon stops cleanly
    /// with exactly one complete run, bound to its account and certified.
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn the_sealed_selection_certifies_with_production_evidence(pool: PgPool) -> Result<()> {
        let tenant = seed_daemon_rehearsal(&pool).await?;
        let fake = CertificateVenue::start().await;
        let daemon = selected(&pool, tenant, &fake.url());
        ensure!(daemon.cutover_evidence.is_some(), "the factory hands over its builder");
        ensure!(observers::built(&fake.url()) == 0, "no USD-M client before the start");
        let running = run(daemon).await?;
        ensure!(observers::built(&fake.url()) == 1, "one USD-M client, in cutover mode");
        ensure!(running.journal.gate().read_only() == Some(ReadOnlyReason::Cutover));
        let report = running.green(&fake).await?;
        ensure!(report["state"] == "no_certificate", "{report}");
        ensure!(report["report"]["decision"]["uid"] == CertificateVenue::UID, "{report}");
        let done = running.certify(&report["report"]["hash"]).await?;
        ensure!(done.status() == 200, "{}", done.status());
        let done: Value = done.json().await?;
        ensure!(done["outcome"] == "complete", "{done}");
        ensure!(running.stop.cause() == STOP_CAUSE);
        running.stopped().await?;
        let written = runs(&pool, tenant).await?;
        ensure!(written == [complete()], "{written:?}");
        ensure!(marker(&pool, tenant).await? == Some(2), "the clean stop's marker");
        ensure!(usdm_on_the_configured_key(&fake)? >= 6, "C6 read for the report and tx1");
        ensure!(observers::built(&fake.url()) == 1);
        fake.shutdown().await;
        Ok(())
    }

    /// A pool on `pool`'s database through a fresh proxy.
    async fn proxied(pool: &PgPool) -> Result<(robson_testkit::db_proxy::DbProxy, PgPool)> {
        let options = pool.connect_options();
        let upstream = tokio::net::lookup_host((options.get_host(), options.get_port()))
            .await?
            .next()
            .context("the fixture's address")?;
        ensure!(upstream.ip().is_loopback());
        let proxy = robson_testkit::db_proxy::DbProxy::start(upstream).await?;
        let url = robson_testkit::daemon_process::database_url_through(
            &std::env::var("DATABASE_URL")?,
            proxy.addr(),
            options.get_database().context("the fixture's database")?,
        )?;
        let proxied = PgPoolOptions::new().max_connections(8).connect(&url).await?;
        Ok((proxy, proxied))
    }

    /// T5: completion's `COMMIT` lands but its answer is lost. The read-back
    /// finds the run complete: 200, `complete`, and the clean stop, with
    /// exactly the rows completion writes. A new daemon of the same tenant
    /// starts pre-activation: no certificate (its route 503), no evidence
    /// builder call and no USD-M client.
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn a_lost_completion_ack_reads_back_complete_and_restarts_pre_activation(
        pool: PgPool,
    ) -> Result<()> {
        use robson_testkit::db_proxy::ProxyMode;

        let tenant = seed_daemon_rehearsal(&pool).await?;
        let fake = CertificateVenue::start().await;
        let (proxy, proxied) = proxied(&pool).await?;
        let running = run(selected(&proxied, tenant, &fake.url())).await?;
        let report = running.green(&fake).await?;
        proxy.set_mode(ProxyMode::DropCommitAckOf("INSERT INTO public.venue_accounts"));
        let done = running.certify(&report["report"]["hash"]).await?;
        ensure!(done.status() == 200, "{}", done.status());
        let done: Value = done.json().await?;
        ensure!(done["outcome"] == "complete", "{done}");
        ensure!(proxy.stats().commit_acks_dropped == 1 && proxy.mode() == ProxyMode::Pass);
        ensure!(running.stop.cause() == STOP_CAUSE);
        running.stopped().await?;
        let written = runs(&pool, tenant).await?;
        ensure!(written == [complete()], "{written:?}");
        let v1: i64 = sqlx::query_scalar("SELECT v1 FROM venue_cutovers WHERE tenant_id = $1")
            .bind(tenant)
            .fetch_one(&pool)
            .await?;
        ensure!(accounting_version(&pool, tenant).await? == Some(v1 + 3), "completion's marker");
        ensure!(marker(&pool, tenant).await? == Some(2));
        ensure!(observers::built(&fake.url()) == 1);

        // The restart: the same sealed selection, its builder counted.
        let mut restarted = selected(&pool, tenant, &fake.url());
        let builder = restarted.cutover_evidence.take().context("the production builder")?;
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        restarted.cutover_evidence = Some(Arc::new(move |reads, epoch, accounting, symbol| {
            counted.fetch_add(1, SeqCst);
            builder(reads, epoch, accounting, symbol)
        }));
        let sent = fake.requests().len();
        let running = run(restarted).await?;
        ensure!(running.journal.gate().read_only() == Some(ReadOnlyReason::PreActivation));
        let route = running.report().await?;
        ensure!(route.status() == 503, "no certificate after completion: {}", route.status());
        running.stop.ask();
        running.stopped().await?;
        ensure!(calls.load(SeqCst) == 0, "no evidence builder call");
        ensure!(observers::built(&fake.url()) == 1, "no USD-M client on the restart");
        ensure!(fake.requests().len() == sent, "the restart sent nothing");
        ensure!(runs(&pool, tenant).await?.len() == 1);
        fake.shutdown().await;
        Ok(())
    }

    /// Which certificate read a stop interrupts.
    #[derive(Debug, Clone, Copy)]
    enum During {
        Report,
        Certify,
    }

    /// T6, one case: a stop while C6's read is held. The client closes the
    /// held `/fapi` connection within 2 s of the stop (its own request bound
    /// is 10 s), nothing more is sent, the daemon stops cleanly within the
    /// stop's deadline (marker 2), and no run, certificate, activation or
    /// venue account is written, nor the accounting version advanced: only
    /// tx1's first insert of the absent row, at its initial version, may land.
    async fn stop_during(pool: &PgPool, during: During) -> Result<()> {
        let tenant = seed_daemon_rehearsal(pool).await?;
        ensure!(accounting_version(pool, tenant).await?.is_none(), "no accounting row");
        let fake = CertificateVenue::start().await;
        let running = run(selected(pool, tenant, &fake.url())).await?;
        let report = running.green(&fake).await?;
        fake.hold_next(FAPI);
        let held = {
            let (http, base) = (running.http.clone(), running.base.clone());
            let hash = report["report"]["hash"].clone();
            tokio::spawn(async move {
                let request = match during {
                    During::Report => http.get(format!("{base}/venue/cutover")),
                    During::Certify => http
                        .post(format!("{base}/venue/cutover/certify"))
                        .json(&json!({ "report_hash": hash })),
                };
                request.bearer_auth(verified_cutover_test_token()).send().await
            })
        };
        tokio::time::timeout(Duration::from_secs(25), async {
            while fake.held() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        let asked = std::time::Instant::now();
        let sent = fake.requests().len();
        running.stop.ask();
        let closed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some((_, at)) = fake.dropped().into_iter().find(|(path, _)| path == FAPI) {
                    return at;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .context("the held USD-M connection was never closed")?;
        let waited = closed.saturating_duration_since(asked);
        ensure!(waited < Duration::from_secs(2), "{during:?}: closed {waited:?} after the stop");
        let began = Instant::now();
        running.stopped().await?;
        ensure!(began.elapsed() < Duration::from_secs(25), "within the stop's deadline");
        // The interrupted request ended with the daemon, whatever it answered.
        let _ = tokio::time::timeout(Duration::from_secs(5), held).await?;
        ensure!(fake.requests().len() == sent, "{during:?}: sent after the stop");
        ensure!(marker(pool, tenant).await? == Some(2), "{during:?}: the clean marker");
        ensure!(runs(pool, tenant).await?.is_empty(), "{during:?}: a run written");
        let written: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM activation_bases WHERE tenant_id = $1),
                    (SELECT count(*) FROM venue_accounts WHERE tenant_id = $1)",
        )
        .bind(tenant)
        .fetch_one(pool)
        .await?;
        ensure!(written == (0, 0), "{during:?}: {written:?}");
        let version = accounting_version(pool, tenant).await?;
        ensure!(matches!(version, None | Some(0)), "{during:?}: version {version:?}");
        fake.shutdown().await;
        Ok(())
    }

    /// T6: a stop during `GET /venue/cutover` with C6's read held (each case
    /// on its own database: the month's state is one row per month).
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn a_stop_cancels_a_held_usdm_read(pool: PgPool) -> Result<()> {
        stop_during(&pool, During::Report).await
    }

    /// T6: a stop during a certify's report read with C6's read held.
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn a_stop_cancels_a_held_usdm_read_during_certify(pool: PgPool) -> Result<()> {
        stop_during(&pool, During::Certify).await
    }

    // ---- C-3a T4, T7a, T9 (b): the real start path, ordinary mode ----

    /// What a certified start's poll did on the loopback venue: the jobs it
    /// observed, its broadcasts, the engine's capital, the venue's requests
    /// and the route answer of a mutation, the month and the stop's marker.
    struct RealBoundary {
        tenant: Uuid,
        month: chrono::NaiveDate,
        b: chrono::DateTime<chrono::Utc>,
        jobs: Vec<crate::operation_observation::probe::JobObservation>,
        broadcasts: Vec<rust_decimal::Decimal>,
        capital: rust_decimal::Decimal,
        read_only: Option<ReadOnlyReason>,
        refused: (u16, Value),
        queries: Vec<(String, String)>,
        unserved: u64,
        marker: Option<i16>,
    }

    /// A tenant certified for the month before the current real one (no
    /// reset of the current month), started through the sealed selection on
    /// the loopback venue answering TIME and B's kline, the poll every 2 s
    /// (a test seam: the steps are the production ones), observed by the
    /// 8p-O probe until the month's reset is applied and engine capital is
    /// its basis; then a mutating route, then the stop. Inside a month's
    /// first two minutes it first waits past B + 120 s.
    async fn real_boundary(pool: &PgPool) -> Result<RealBoundary> {
        use chrono::{Datelike as _, TimeDelta, Utc};
        use tracing::instrument::WithSubscriber as _;

        use crate::{
            daemon::ordinary_tick_tests::{b_of, certified},
            operation_observation::probe::Probe,
        };
        let today = Utc::now();
        let month = chrono::NaiveDate::from_ymd_opt(today.year(), today.month(), 1)
            .context("this month")?;
        let b = b_of(month);
        if let Ok(early) = (b + TimeDelta::seconds(120) - Utc::now()).to_std() {
            tokio::time::sleep(early).await;
        }
        let fixture = certified(pool, month).await?;
        let fake = CertificateVenue::start().await;
        fake.script_boundary_mark(b.timestamp_millis() - 60_000, "97000.5");
        let mut daemon = selected(pool, fixture.tenant, &fake.url());
        daemon.poll_seams.interval = Some(Duration::from_secs(2));
        let manager = Arc::clone(&daemon.position_manager);
        let mut events = daemon.event_bus.subscribe();
        let (bound, mut listening) = tokio::sync::watch::channel(None);
        daemon.cutover_test_api = Some((test_google_auth_config(), bound));
        let journal = Arc::clone(&daemon.order_journal);
        let probe = Probe::new();
        let stop = StopRequest::default();
        let run = daemon.run_until(stop.clone()).with_subscriber(probe.dispatch());
        let task = tokio::spawn(Box::pin(run));
        let addr =
            *tokio::time::timeout(Duration::from_secs(8), listening.wait_for(Option::is_some))
                .await??;
        let addr = addr.context("the daemon's API listener")?;
        let reset = "SELECT capital_base FROM monthly_state WHERE (year, month) = ($1, $2) \
             AND boundary_reset_at IS NOT NULL";
        tokio::time::timeout(Duration::from_secs(150), async {
            loop {
                let based: Option<rust_decimal::Decimal> = sqlx::query_scalar(reset)
                    .bind(month.year())
                    .bind(month.month() as i16)
                    .fetch_optional(pool)
                    .await
                    .unwrap();
                if let Some(base) = based {
                    if manager.read().await.engine_capital() == base {
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        })
        .await
        .context("the month's reset published and synchronized")?;
        let http =
            reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(10)).build()?;
        let refused = http
            .post(format!("http://{addr}/positions"))
            .bearer_auth(verified_cutover_test_token())
            .body("invalid json")
            .send()
            .await?;
        let refused = (refused.status().as_u16(), refused.json::<Value>().await?);
        let read_only = journal.gate().read_only();
        stop.ask();
        tokio::time::timeout(Duration::from_secs(30), task).await???;
        let jobs = probe.take_jobs();
        probe.release();
        let mut broadcasts = Vec::new();
        while let Some(event) = events.try_recv() {
            if let Ok(crate::event_bus::DaemonEvent::MonthBoundaryProcessed {
                capital_base, ..
            }) = event
            {
                broadcasts.push(capital_base);
            }
        }
        let capital = manager.read().await.engine_capital();
        let real = RealBoundary {
            tenant: fixture.tenant,
            month,
            b,
            jobs,
            broadcasts,
            capital,
            read_only,
            refused,
            queries: fake.queries(),
            unserved: fake.unserved(),
            marker: marker(pool, fixture.tenant).await?,
        };
        fake.shutdown().await;
        Ok(real)
    }

    /// C-3a T4 (§1.1, §1.4, §1.6, §1.8) and T9 (b): a certified start without
    /// the current month's reset publishes it. The start's pending row
    /// precedes revision 1, completed at the owner's first valid sample with
    /// the loopback's close as its mark and its clock evidence measured from
    /// that sample's receive bracket by Root's §7.1 convention; the reset
    /// appended once and applied at the positive basis; one broadcast;
    /// engine capital that basis. The gate stays pre-activation, a mutation
    /// answers 409 `pre_activation`, the venue saw only TIME and one kline,
    /// and the stop is clean.
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn a_start_without_the_current_months_reset_publishes_it(pool: PgPool) -> Result<()> {
        use chrono::Datelike as _;
        use rust_decimal_macros::dec;
        let real = real_boundary(&pool).await?;
        type Revision = (
            rust_decimal::Decimal,
            chrono::DateTime<chrono::Utc>,
            Uuid,
            i64,
            i64,
            String,
            chrono::DateTime<chrono::Utc>,
        );
        let (mark, computed_at, sample, wall, mono, verdict, pending_since): Revision =
            sqlx::query_as(
                "SELECT r.mark_price, r.computed_at, r.computed_clock_sample_id, \
                 r.computed_clock_wall_delta_ms, r.computed_clock_mono_delta_ms, \
                 r.computed_clock_verdict, s.pending_since FROM boundary_snapshot_revisions r \
                 JOIN boundary_snapshots s USING (tenant_id, venue_id, month) \
                 WHERE r.tenant_id = $1 AND r.month = $2 AND r.revision = 1",
            )
            .bind(real.tenant)
            .bind(real.month)
            .fetch_one(&pool)
            .await?;
        ensure!(mark == dec!(97000.5) && verdict == "valid", "{mark} {verdict}");
        ensure!(pending_since < computed_at, "the pending row first");
        // T9 (b): the owner's own sample, and the deltas from its receive.
        let (receive_seconds, receive_nanoseconds, owned): (i64, i32, bool) = sqlx::query_as(
            "SELECT c.receive_wall_seconds, c.receive_wall_nanoseconds, \
             c.process_epoch = (SELECT epoch_id FROM process_epochs WHERE tenant_id = $2 \
             ORDER BY epoch_seq DESC LIMIT 1) FROM clock_samples c WHERE c.sample_id = $1",
        )
        .bind(sample)
        .bind(real.tenant)
        .fetch_one(&pool)
        .await?;
        ensure!(owned, "the started owner's published sample");
        let receive_ms = receive_seconds * 1_000 + i64::from(receive_nanoseconds) / 1_000_000;
        ensure!(
            wall == computed_at.timestamp_millis() - receive_ms,
            "{wall} {computed_at} {receive_ms}"
        );
        ensure!(mono >= 0 && (wall - mono).abs() <= 50, "{wall} {mono}");
        let command = crate::boundary::reset_command_id(
            robson_exec::venue::VenueId::BINANCE_SPOT,
            real.month.year(),
            real.month.month(),
        );
        let appended: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM event_log WHERE tenant_id = $1 AND command_id = $2",
        )
        .bind(real.tenant)
        .bind(command)
        .fetch_one(&pool)
        .await?;
        ensure!(appended == 1, "the reset appended once");
        ensure!(real.broadcasts == [dec!(1805)], "{:?}", real.broadcasts);
        ensure!(real.capital == dec!(1805), "{}", real.capital);
        ensure!(real.read_only == Some(ReadOnlyReason::PreActivation));
        ensure!(
            real.refused.0 == 409 && real.refused.1["error"] == "pre_activation",
            "{:?}",
            real.refused
        );
        let paths: Vec<&str> = real.queries.iter().map(|(path, _)| path.as_str()).collect();
        ensure!(
            paths.iter().all(|p| *p == "/api/v3/time" || *p == "/api/v3/klines"),
            "{paths:?}"
        );
        let klines: Vec<&String> = real
            .queries
            .iter()
            .filter(|(p, _)| p == "/api/v3/klines")
            .map(|(_, q)| q)
            .collect();
        let start = format!("startTime={}", real.b.timestamp_millis() - 60_000);
        ensure!(klines.len() == 1 && klines[0].split('&').any(|f| f == start), "{klines:?}");
        ensure!(real.unserved == 0);
        ensure!(real.marker == Some(2), "the clean stop's marker");
        Ok(())
    }

    /// C-3a T7a (§2): the worst ordinary tick measured on the real reads: the
    /// first tick that completes and publishes the month, after the owner's
    /// first valid sample (every earlier tick refused completion, so the
    /// partitions are still its): the tick 9 statements and 12 scored,
    /// completion 12 statements and 13 scored, the mark one HTTP submission
    /// (2), the publication its view with the nested append and apply (3),
    /// the first reset 12, the capital observation 10; none above 15.
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn the_worst_tick_is_measured_on_real_reads(pool: PgPool) -> Result<()> {
        let real = real_boundary(&pool).await?;
        let jobs = &real.jobs;
        let completed = jobs
            .iter()
            .position(|job| job.0 == "boundary_completion" && job.5 == 1)
            .context("a completion")?;
        let tick = jobs[..completed]
            .iter()
            .rposition(|job| job.0 == "boundary_tick")
            .context("its tick")?;
        let next = |label: &str| {
            jobs[completed..]
                .iter()
                .find(|job| job.0 == label)
                .cloned()
                .context(label.to_string())
        };
        let own =
            |job: &crate::operation_observation::probe::JobObservation| job.1.iter().sum::<u64>();
        eprintln!("C-3a measured on real reads: {:?}", &jobs[tick..]);
        let ticked = &jobs[tick];
        ensure!((own(ticked), ticked.2, ticked.3) == (9, 12, false), "{ticked:?}");
        let completion = &jobs[completed];
        ensure!(
            (own(completion), completion.2, completion.3) == (12, 13, false),
            "{completion:?}"
        );
        let mark = next("boundary_mark")?;
        ensure!(mark == ("boundary_mark", [0, 0, 0, 0], 2, false, false, 1), "{mark:?}");
        let publication = next("boundary_publication")?;
        ensure!(
            (own(&publication), publication.2, publication.5) == (1, 3, 1),
            "{publication:?}"
        );
        let reset = next("boundary_first_reset")?;
        ensure!((reset.2, reset.3) == (12, false), "{reset:?}");
        let observation = next("capital_observation")?;
        ensure!((observation.2, observation.3) == (10, false), "{observation:?}");
        ensure!(jobs.iter().all(|job| !job.3), "none above 15: {jobs:?}");
        Ok(())
    }
}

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
}

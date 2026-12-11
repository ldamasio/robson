//! 8l-7b on PostgreSQL: the authorization transaction of a balance entry
//! (8l PLAN-r4 §6.8, §7.1, §7.2, §8 row 8l-7). Four statements; `decide` only
//! with the row held at the expected version; every error retires the
//! connection; a lost ROLLBACK answer never authorizes; a writer holding the
//! row past the lock bound refuses; a client that goes silent with the row
//! held loses it to the server's idle bound within 1.5 s.
use std::{
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

use anyhow::{ensure, Result};
use robson_testkit::{
    daemon_process::database_url_through,
    db_proxy::{DbProxy, ProxyMode},
};
use sqlx::{postgres::PgPoolOptions, Connection as _, PgConnection, PgPool};
use uuid::Uuid;

use super::{PgJournalBackend, AUTHORIZATION_BOUNDS, AUTHORIZATION_ROW};

const SPOT: &str = "binance:spot";

async fn account(pool: &PgPool) -> Result<Uuid> {
    let tenant = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounting_state (tenant_id, venue_id, budget_model)
         VALUES ($1, $2, 'net_from_start_non_expanding_v1')",
    )
    .bind(tenant)
    .bind(SPOT)
    .execute(pool)
    .await?;
    Ok(tenant)
}

async fn version(pool: &PgPool, tenant: Uuid) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT version FROM accounting_state WHERE (tenant_id, venue_id) = ($1, $2)",
    )
    .bind(tenant)
    .bind(SPOT)
    .fetch_one(pool)
    .await?)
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
        .min_connections(1)
        .test_before_acquire(false)
        .connect(&url)
        .await?;
    Ok((proxy, proxied))
}

/// Whether another session can take the row now.
async fn row_free(pool: &PgPool, tenant: Uuid) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let taken = sqlx::query(
        "SELECT version FROM accounting_state WHERE (tenant_id, venue_id) = ($1, $2) FOR UPDATE NOWAIT",
    )
    .bind(tenant)
    .bind(SPOT)
    .fetch_optional(&mut *tx)
    .await;
    tx.rollback().await?;
    Ok(taken.is_ok())
}

/// The first instant the row is free again, polled every 20 ms up to 3 s.
async fn freed_within(pool: &PgPool, tenant: Uuid, started: Instant) -> Result<Duration> {
    while started.elapsed() < Duration::from_secs(3) {
        if row_free(pool, tenant).await? {
            return Ok(started.elapsed());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    anyhow::bail!("the row was still held after 3 s")
}

/// At the expected version: five statements (the certificate's key before the
/// row), `decide` once with the row held, nothing written.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_authorization_is_four_statements_holding_the_row(pool: PgPool) -> Result<()> {
    let tenant = account(&pool).await?;
    let v = version(&pool, tenant).await?;
    let (proxy, proxied) = proxied(&pool).await?;
    let backend = PgJournalBackend::new(&proxied, tenant).with_balance_account(true);
    proxy.enable_exact_query_trace(16);
    let calls = AtomicU32::new(0);
    let mut held = None;
    let options = pool.connect_options().as_ref().clone();
    let mut decide = || {
        calls.fetch_add(1, Ordering::SeqCst);
        // From another session, on its own thread and runtime: the row is
        // held while decide runs.
        let options = options.clone();
        let free = std::thread::spawn(move || {
            let runtime =
                tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async move {
                let mut other = PgConnection::connect_with(&options).await?;
                let mut tx = other.begin().await?;
                let taken = sqlx::query(
                    "SELECT version FROM accounting_state WHERE (tenant_id, venue_id) = ($1, $2) FOR UPDATE NOWAIT",
                )
                .bind(tenant)
                .bind(SPOT)
                .fetch_optional(&mut *tx)
                .await;
                tx.rollback().await?;
                Ok::<bool, sqlx::Error>(taken.is_ok())
            })
        })
        .join()
        .unwrap();
        held = Some(free.map(|free| !free).map_err(|e| e.to_string()));
        true
    };
    let result = backend.authorize_balance_entry(SPOT, v, &mut decide).await;
    ensure!(result.is_ok(), "{result:?}");
    ensure!(calls.load(Ordering::SeqCst) == 1);
    ensure!(matches!(held, Some(Ok(true))), "the row was held during decide: {held:?}");
    let trace = proxy.query_trace();
    ensure!(
        trace.len() == 5
            && trace[0].eq_ignore_ascii_case("BEGIN")
            && trace[1] == AUTHORIZATION_BOUNDS
            && trace[2] == robson_eventlog::certificate::PARTICIPATE
            && trace[3] == AUTHORIZATION_ROW
            && trace[4].eq_ignore_ascii_case("ROLLBACK"),
        "{trace:?}"
    );
    ensure!(version(&pool, tenant).await? == v, "nothing written");
    Ok(())
}

/// A moved version and a refused `decide` each refuse; the connection is
/// retired (its relay closes) and the row is free.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn every_refusal_retires_its_connection(pool: PgPool) -> Result<()> {
    let tenant = account(&pool).await?;
    let v = version(&pool, tenant).await?;
    let (proxy, proxied) = proxied(&pool).await?;
    let backend = PgJournalBackend::new(&proxied, tenant).with_balance_account(true);

    let closed = proxy.closed_relays();
    let mut called = false;
    let moved = backend
        .authorize_balance_entry(SPOT, v + 1, &mut || {
            called = true;
            true
        })
        .await;
    ensure!(matches!(&moved, Err(why) if why.contains("not the expected")), "{moved:?}");
    ensure!(!called, "decide never runs at another version");

    let refused = backend.authorize_balance_entry(SPOT, v, &mut || false).await;
    ensure!(
        matches!(&refused, Err(why) if why.contains("refused at its ticket")),
        "{refused:?}"
    );

    let started = Instant::now();
    while proxy.closed_relays() < closed + 2 && started.elapsed() < Duration::from_secs(2) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    ensure!(proxy.closed_relays() >= closed + 2, "both connections retired");
    ensure!(row_free(&pool, tenant).await?, "the row is free");
    Ok(())
}

/// The ROLLBACK applied but its answer lost: never `Ok`, the connection
/// retired, the row free within 1.5 s.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_lost_rollback_answer_never_authorizes(pool: PgPool) -> Result<()> {
    let tenant = account(&pool).await?;
    let v = version(&pool, tenant).await?;
    let (proxy, proxied) = proxied(&pool).await?;
    let backend = PgJournalBackend::new(&proxied, tenant).with_balance_account(true);
    proxy.set_mode(ProxyMode::DropRollbackAckOf("FOR UPDATE"));
    let started = Instant::now();
    let result = backend.authorize_balance_entry(SPOT, v, &mut || true).await;
    ensure!(result.is_err(), "{result:?}");
    ensure!(proxy.rollback_acks_dropped() == 1);
    let freed = freed_within(&pool, tenant, started).await?;
    ensure!(freed <= Duration::from_millis(1500), "{freed:?}");
    Ok(())
}

/// A writer holding the row past the 200 ms lock bound refuses the
/// authorization well inside its deadline; one releasing it sooner, without a
/// bump, lets it through.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_writer_on_the_row_delays_or_refuses(pool: PgPool) -> Result<()> {
    let tenant = account(&pool).await?;
    let v = version(&pool, tenant).await?;
    let backend = PgJournalBackend::new(&pool, tenant).with_balance_account(true);
    for (hold, authorized) in [
        (Duration::from_millis(80), true),
        (Duration::from_millis(700), false),
    ] {
        let mut writer = pool.begin().await?;
        sqlx::query(
            "SELECT version FROM accounting_state WHERE (tenant_id, venue_id) = ($1, $2) FOR UPDATE",
        )
        .bind(tenant)
        .bind(SPOT)
        .execute(&mut *writer)
        .await?;
        let mut admit = || true;
        let authorize = async {
            let started = Instant::now();
            let result = backend.authorize_balance_entry(SPOT, v, &mut admit).await;
            (result, started.elapsed())
        };
        let release = async {
            tokio::time::sleep(hold).await;
            writer.rollback().await
        };
        let ((result, took), released) = tokio::join!(authorize, release);
        released?;
        ensure!(result.is_ok() == authorized, "{hold:?}: {result:?}");
        if !authorized {
            ensure!(
                took < Duration::from_millis(450),
                "the 200 ms lock bound, not the 500 ms statement bound: {took:?}"
            );
        }
    }
    Ok(())
}

/// The server stops answering after the ticket (the proxy swallows the
/// ROLLBACK): the 1 s client deadline refuses, never `Ok`; the connection is
/// retired (its relay closes) and the server frees the row.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_client_deadline_refuses_a_silent_rollback(pool: PgPool) -> Result<()> {
    let tenant = account(&pool).await?;
    let v = version(&pool, tenant).await?;
    let (proxy, proxied) = proxied(&pool).await?;
    let backend = PgJournalBackend::new(&proxied, tenant).with_balance_account(true);
    let closed = proxy.closed_relays();
    let started = Instant::now();
    let mut silence = || {
        proxy.set_mode(ProxyMode::Blackhole);
        true
    };
    let result = backend.authorize_balance_entry(SPOT, v, &mut silence).await;
    let took = started.elapsed();
    ensure!(matches!(&result, Err(why) if why.contains("1 s deadline")), "{result:?}");
    ensure!(
        took >= Duration::from_millis(900) && took < Duration::from_millis(1500),
        "{took:?}"
    );
    proxy.set_mode(ProxyMode::Pass);
    let freed = freed_within(&pool, tenant, Instant::now()).await?;
    ensure!(freed <= Duration::from_millis(1500), "{freed:?}");
    ensure!(proxy.closed_relays() > closed, "the connection was retired");
    Ok(())
}

/// The bounds the authorization sets are PLAN-r4 §6.8's: lock 200 ms,
/// statement 500 ms, idle 1 s, transaction-local.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_bounds_are_plan_r4s(pool: PgPool) -> Result<()> {
    let mut connection = pool.acquire().await?;
    let mut tx = connection.begin().await?;
    sqlx::query(AUTHORIZATION_BOUNDS).execute(&mut *tx).await?;
    let (lock, statement, idle): (String, String, String) = sqlx::query_as(
        "SELECT current_setting('lock_timeout'), current_setting('statement_timeout'),
                current_setting('idle_in_transaction_session_timeout')",
    )
    .fetch_one(&mut *tx)
    .await?;
    ensure!((lock.as_str(), statement.as_str(), idle.as_str()) == ("200ms", "500ms", "1s"));
    tx.rollback().await?;
    Ok(())
}

/// [AE] A client that took the row with the authorization's own bounds and
/// then went silent, its connection still open: the server's idle bound ends
/// the session and frees the row within 1.5 s.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn lost_response_releases_the_row_within_the_idle_bound(pool: PgPool) -> Result<()> {
    let tenant = account(&pool).await?;
    let mut silent = PgConnection::connect_with(&pool.connect_options()).await?;
    sqlx::raw_sql("BEGIN").execute(&mut silent).await?;
    sqlx::query(AUTHORIZATION_BOUNDS).execute(&mut silent).await?;
    sqlx::query(AUTHORIZATION_ROW)
        .bind(tenant)
        .bind(SPOT)
        .fetch_one(&mut silent)
        .await?;
    let started = Instant::now();
    ensure!(!row_free(&pool, tenant).await?, "held by the silent client");
    let freed = freed_within(&pool, tenant, started).await?;
    ensure!(freed <= Duration::from_millis(1500), "{freed:?}");
    // The silent connection is still open on the client side; the server
    // ended its session.
    ensure!(sqlx::query("SELECT 1").execute(&mut silent).await.is_err());
    Ok(())
}

/// A legacy journal's backend refuses.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_legacy_backend_refuses(pool: PgPool) -> Result<()> {
    let tenant = account(&pool).await?;
    let backend = PgJournalBackend::new(&pool, tenant);
    ensure!(backend.authorize_balance_entry(SPOT, 1, &mut || true).await.is_err());
    Ok(())
}

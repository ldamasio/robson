//! 8k-3a proofs on PostgreSQL (PLAN-r2 §8): the non-trading scope's pre and
//! post statement through the one connection owner, the capture's
//! invalidity marks before pre and after post, the pre reader's bounded
//! materialization, statement counts by proxy and the statement's bound at
//! 8l's cardinality.
use std::{sync::Arc, time::Duration};

use anyhow::{ensure, Context, Result};
use robson_exec::{
    gate::{IncidentReason, OperationGate, PendingEvidence},
    order_journal::{OrderJournal, StubJournalBackend},
    venue::VenueId,
};
use robson_testkit::{daemon_process::database_url_through, db_proxy::DbProxy};
use rust_decimal_macros::dec;
use sqlx::{
    postgres::{PgArguments, PgConnectOptions},
    query::Query,
    PgPool, Postgres, Row,
};
use tokio::time::Instant;
use uuid::Uuid;

use super::{
    snapshot::{read_non_trading, PRE_ROW_CAP},
    *,
};

const UID: &str = "4242";
const NON_TRADING: &str = include_str!("non_trading.sql");

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

fn interval() -> ObservationInterval {
    ObservationInterval { start_ns: 0, end_ns: 1, cut_ns: 0 }
}

fn valid() -> ClockOutcome {
    ClockOutcome::Valid(interval())
}

/// A gate with no epoch and no pending slot (its evidence is Unbound).
fn gate(venue: &VenueId) -> Arc<OperationGate> {
    OrderJournal::new(Arc::new(StubJournalBackend::default()), venue).gate().clone()
}

/// One balance-account tenant bound to its scope's UID, on its live epoch,
/// with an empty Spot ledger and no order-set generation.
struct Fixture {
    tenant: Uuid,
    scope: String,
    epoch: Uuid,
    venue: VenueId,
}

impl Fixture {
    async fn new(pool: &PgPool) -> Result<Self> {
        let tenant = Uuid::now_v7();
        Self::bound(pool, tenant, VenueId::BINANCE_SPOT, &format!("nt-{tenant}"), Uuid::now_v7())
            .await
    }

    /// The same with every identity chosen, a malformed one included.
    async fn bound(
        pool: &PgPool,
        tenant: Uuid,
        venue: &str,
        scope: &str,
        epoch: Uuid,
    ) -> Result<Self> {
        sqlx::query("INSERT INTO accounting_state (tenant_id,venue_id,budget_model) VALUES ($1,$2,'net_from_start_non_expanding_v1')")
            .bind(tenant).bind(venue).execute(pool).await?;
        // Bound to a cutover run of the tenant (M56's foreign key).
        sqlx::query(include_str!("../../tests/fixtures/bound_venue_account.sql"))
            .bind(venue)
            .bind(scope)
            .bind(tenant)
            .bind(UID)
            .execute(pool)
            .await?;
        Self::epoch_of(pool, tenant, epoch).await?;
        Ok(Self {
            tenant,
            scope: scope.to_string(),
            epoch,
            venue: VenueId::new(venue),
        })
    }

    async fn epoch_of(pool: &PgPool, tenant: Uuid, epoch: Uuid) -> Result<()> {
        sqlx::query("INSERT INTO process_epochs (epoch_id,tenant_id,binary_version) VALUES ($1,$2,'8k-3a-fixture')")
            .bind(epoch).bind(tenant).execute(pool).await?;
        Ok(())
    }

    fn scope_as<'a>(&'a self, account_scope: &'a str, uid: &'a str) -> ScanScope<'a> {
        ScanScope {
            detector: DetectorScope {
                expected: ExpectedGeneration {
                    tenant_id: self.tenant,
                    venue: &self.venue,
                    account_scope,
                    generation_id: Uuid::nil(),
                    process_epoch: self.epoch,
                    source_audit_id: Uuid::nil(),
                },
                uid,
                operated: "BTCUSDT",
                base_asset: "BTC",
            },
            quote_asset: "USDT",
        }
    }

    fn scope(&self) -> ScanScope<'_> {
        self.scope_as(&self.scope, UID)
    }

    async fn version(&self, pool: &PgPool) -> Result<i64> {
        Ok(sqlx::query_scalar("SELECT version FROM accounting_state WHERE tenant_id=$1")
            .bind(self.tenant)
            .fetch_one(pool)
            .await?)
    }

    /// A bump, as every ledger write makes in its own transaction.
    async fn bump(&self, pool: &PgPool) -> Result<()> {
        sqlx::query("UPDATE accounting_state SET version = version + 1 WHERE tenant_id=$1")
            .bind(self.tenant)
            .execute(pool)
            .await?;
        Ok(())
    }

    /// An open leg of `scope` (its route and admission first), no bump.
    async fn leg(&self, pool: &PgPool, scope: &str) -> Result<()> {
        let (leg, admission) = (Uuid::now_v7(), Uuid::now_v7());
        sqlx::query("INSERT INTO leg_routes VALUES ($1,$2,'binance:spot',$3,now())")
            .bind(leg)
            .bind(self.tenant)
            .bind(scope)
            .execute(pool)
            .await?;
        sqlx::query("INSERT INTO balance_leg_admissions (entry_intent_id,position_id,tenant_id,venue_id,account_scope,symbol,decided_month,taker_bps,gap_bps,notional_margin_bps,min_notional,lot_step,fee_asset_policy,envelope_source,envelope_as_of,envelope_hash,planned_qty,requested_qty,reference_price,remainder_reserve,admission_charge,initial_trigger,created_at)
            VALUES ($1,$2,$3,'binance:spot',$4,'BTCUSDT','2026-11-01',10,10,2,5,0.00001,'base','fixture rules',now(),'fixture-hash',1,1,100,0.1,1,90,now())")
            .bind(admission).bind(leg).bind(self.tenant).bind(scope).execute(pool).await?;
        sqlx::query("INSERT INTO balance_legs (position_id,tenant_id,venue_id,account_scope,symbol,admission_intent_id,decided_month,target_trigger,created_at)
            VALUES ($1,$2,'binance:spot',$3,'BTCUSDT',$4,'2026-11-01',90,now())")
            .bind(leg).bind(self.tenant).bind(scope).bind(admission).execute(pool).await?;
        Ok(())
    }

    /// A discovered venue order of `scope`, no bump.
    async fn order(&self, pool: &PgPool, scope: &str) -> Result<()> {
        sqlx::query("INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,last_client_order_id,owner,side,order_type,orig_qty,status,phase,last_checked_at,live_seen_at)
            VALUES ('binance:spot',$1,'BTCUSDT','7001',$2,'web-1','web-1','discovered','BUY','LIMIT',1,'NEW','live',now(),now())")
            .bind(scope).bind(self.tenant).execute(pool).await?;
        Ok(())
    }

    /// An intent of `venue` and `scope`, no bump.
    async fn intent(&self, pool: &PgPool, venue: &str, scope: &str) -> Result<()> {
        sqlx::query("INSERT INTO order_intents (intent_id,tenant_id,venue_id,account_scope,client_order_id,kind,params,created_at) VALUES ($1,$2,$3,$4,$5,'entry','{}',now())")
            .bind(Uuid::now_v7()).bind(self.tenant).bind(venue).bind(scope).bind(Uuid::now_v7().simple().to_string())
            .execute(pool).await?;
        Ok(())
    }
}

/// The non-trading statement's binds (pre: no expected version).
fn non_trading<'q>(
    sql: &'q str,
    f: &'q Fixture,
    account_scope: &'q str,
) -> Query<'q, Postgres, PgArguments> {
    sqlx::query(sql)
        .bind(f.tenant)
        .bind(f.venue.as_str())
        .bind(account_scope)
        .bind(f.epoch)
        .bind(UID)
        .bind(None::<i64>)
}

/// A capture, `change` after its pre, then `still`.
async fn still_after(
    f: &Fixture,
    options: &PgConnectOptions,
    gate: &OperationGate,
    change: impl FnOnce(),
) -> Result<AttemptOutcome> {
    let capture = Capture::before(gate, options, &f.scope(), deadline()).await;
    let capture = capture.map_err(|e| anyhow::anyhow!("{e:?}"))?;
    change();
    Ok(capture.still(gate, options, &f.scope(), deadline(), valid).await)
}

/// Connect options through a counting proxy.
async fn proxied(pool: &PgPool) -> Result<(DbProxy, PgConnectOptions)> {
    let options = pool.connect_options();
    let upstream = tokio::net::lookup_host((options.get_host(), options.get_port()))
        .await?
        .next()
        .context("host")?;
    let proxy = DbProxy::start(upstream).await?;
    let database = options.get_database().context("database")?;
    let url = database_url_through(&std::env::var("DATABASE_URL")?, proxy.addr(), database)?;
    Ok((proxy, url.parse()?))
}

/// The capture's two statements, one fresh connection each and nothing
/// else: the pre (`v₀`) and the post with `v₀` (8l-5's two pre-reads).
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn non_trading_scope_reads_v0_on_an_empty_ledger(pool: PgPool) -> Result<()> {
    let f = Fixture::new(&pool).await?;
    f.bump(&pool).await?;
    let gate = gate(&f.venue);
    let (proxy, options) = proxied(&pool).await?;
    proxy.enable_exact_query_trace(8);
    let start = proxy.stats();
    let capture = Capture::before(&gate, &options, &f.scope(), deadline()).await;
    let capture = capture.map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let pre = proxy.stats();
    ensure!(
        capture.pre == PreSnapshot { version: 1, ..PreSnapshot::default() },
        "{capture:?}"
    );
    ensure!(capture.marks == gate.invalidity_marks(), "{capture:?}");
    ensure!(capture.marks.pending == PendingEvidence::Unbound);
    ensure!((pre.statements - start.statements, pre.connections - start.connections) == (1, 1));
    let outcome = capture.still(&gate, &options, &f.scope(), deadline(), valid).await;
    ensure!(outcome == AttemptOutcome::Qualified(interval()), "{outcome:?}");
    let post = proxy.stats();
    ensure!((post.statements - pre.statements, post.connections - pre.connections) == (1, 1));
    let trace = proxy.query_trace();
    ensure!(
        trace.len() == 2 && trace.iter().all(|s| s.contains("AS uid_bound")),
        "{trace:?}"
    );
    println!("NON_TRADING_COUNTS pre_sql=1 post_sql=1 connections=2 trace={}", trace.len());
    Ok(())
}

/// A3: a leg, a venue order or an intent of the scope refuses the scope
/// (permanent within a scan); rows of another scope or venue are ignored. A
/// row that appears between pre and post refuses the post.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_non_trading_scan_refuses_a_ledger_with_rows(pool: PgPool) -> Result<()> {
    let options = pool.connect_options();
    for row in ["leg", "order", "intent"] {
        let f = Fixture::new(&pool).await?;
        let gate = gate(&f.venue);
        let other = format!("{}-other", f.scope);
        // Another scope's ledger, another venue's journal: ignored.
        f.leg(&pool, &other).await?;
        f.order(&pool, &other).await?;
        f.intent(&pool, &other, &other).await?;
        f.intent(&pool, "binance:usdm", &f.scope).await?;
        let capture = Capture::before(&gate, &options, &f.scope(), deadline()).await;
        let capture = capture.map_err(|e| anyhow::anyhow!("{row}: {e:?}"))?;
        match row {
            "leg" => f.leg(&pool, &f.scope).await?,
            "order" => f.order(&pool, &f.scope).await?,
            _ => f.intent(&pool, "binance:spot", &f.scope).await?,
        }
        // The row came without a bump: the post still refuses it.
        let outcome = capture.still(&gate, &options, &f.scope(), deadline(), valid).await;
        let moved = AttemptOutcome::Unqualified(UnqualifiedReason::VersionChanged);
        ensure!(outcome == moved, "{row}: {outcome:?}");
        let refused = Capture::before(&gate, &options, &f.scope(), deadline()).await;
        ensure!(matches!(refused, Err(UnqualifiedReason::LedgerNotEmpty)), "{row}: {refused:?}");
        ensure!(UnqualifiedReason::LedgerNotEmpty.permanent());
    }
    Ok(())
}

/// No accounting row, another UID, a newer epoch and a clean-stopped epoch
/// each refuse the scope.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_non_trading_scope_refuses_an_unbound_or_stale_scope(pool: PgPool) -> Result<()> {
    let options = pool.connect_options();
    let refused = |result: Result<Capture, UnqualifiedReason>| {
        matches!(result, Err(UnqualifiedReason::Scope))
    };
    let f = Fixture::new(&pool).await?;
    let gate = gate(&f.venue);
    // No accounting row for this tenant.
    let unknown = Fixture {
        tenant: Uuid::now_v7(),
        scope: f.scope.clone(),
        epoch: f.epoch,
        venue: VenueId::new(VenueId::BINANCE_SPOT),
    };
    ensure!(refused(Capture::before(&gate, &options, &unknown.scope(), deadline()).await));
    ensure!(refused(
        Capture::before(&gate, &options, &f.scope_as(&f.scope, "4243"), deadline()).await
    ));
    ensure!(refused(
        Capture::before(&gate, &options, &f.scope_as("unbound", UID), deadline()).await
    ));
    ensure!(Capture::before(&gate, &options, &f.scope(), deadline()).await.is_ok());
    // A newer epoch of the tenant.
    let newer = Fixture::new(&pool).await?;
    Fixture::epoch_of(&pool, newer.tenant, Uuid::now_v7()).await?;
    ensure!(refused(Capture::before(&gate, &options, &newer.scope(), deadline()).await));
    // A clean-stopped epoch.
    sqlx::query(
        "UPDATE process_epochs SET clean_stop_at = now(), marker_version = 1 WHERE epoch_id = $1",
    )
    .bind(f.epoch)
    .execute(&pool)
    .await?;
    ensure!(refused(Capture::before(&gate, &options, &f.scope(), deadline()).await));
    Ok(())
}

/// Review r1: a malformed scope is refused before any connection, even with
/// backing rows the statement alone would match: another venue, a nil tenant,
/// a nil process epoch, a blank account scope; and a blank UID or pair.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_malformed_scope_is_refused_before_any_statement(pool: PgPool) -> Result<()> {
    let (proxy, options) = proxied(&pool).await?;
    let spot = VenueId::BINANCE_SPOT;
    let malformed = [
        Fixture::bound(&pool, Uuid::now_v7(), VenueId::BINANCE_USDM, "nt-usdm", Uuid::now_v7())
            .await?,
        Fixture::bound(&pool, Uuid::now_v7(), spot, "nt-nil-epoch", Uuid::nil()).await?,
        Fixture::bound(&pool, Uuid::now_v7(), spot, " ", Uuid::now_v7()).await?,
    ];
    // A nil tenant has no backing rows on the composed schema: its venue
    // account must name a cutover run (M56) and a run refuses a nil tenant
    // (venue_cutovers_ids). The capture refuses it before any statement all
    // the same.
    let nil_tenant = Fixture {
        tenant: Uuid::nil(),
        scope: "nt-nil-tenant".into(),
        epoch: Uuid::now_v7(),
        venue: VenueId::new(spot),
    };
    let gate = gate(&VenueId::new(spot));
    for f in &malformed {
        // The backing rows match: the statement alone would qualify it.
        let row = non_trading(NON_TRADING, f, &f.scope).fetch_one(&pool).await?;
        let flags: (i64, bool, bool, bool) = sqlx::FromRow::from_row(&row)?;
        ensure!(flags == (0, true, true, true), "{}: {flags:?}", f.scope);
    }
    for f in malformed.iter().chain([&nil_tenant]) {
        let before = proxy.stats().connections;
        let refused = Capture::before(&gate, &options, &f.scope(), deadline()).await;
        ensure!(matches!(refused, Err(UnqualifiedReason::Scope)), "{}: {refused:?}", f.scope);
        ensure!(proxy.stats().connections == before, "{}: no connection", f.scope);
    }
    let f = Fixture::new(&pool).await?;
    let mut blank = f.scope();
    blank.detector.operated = "";
    for scope in [f.scope_as(&f.scope, ""), blank] {
        let refused = Capture::before(&gate, &options, &scope, deadline()).await;
        ensure!(matches!(refused, Err(UnqualifiedReason::Scope)), "{refused:?}");
    }
    ensure!(proxy.stats().connections == 0, "nothing connected");
    ensure!(Capture::before(&gate, &options, &f.scope(), deadline()).await.is_ok());
    Ok(())
}

/// A4: a version change between pre and post refuses the attempt; one
/// before pre is only its `v₀`.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_version_change_between_pre_and_post_unqualifies(pool: PgPool) -> Result<()> {
    let options = pool.connect_options();
    let f = Fixture::new(&pool).await?;
    let gate = gate(&f.venue);
    f.bump(&pool).await?;
    let capture = Capture::before(&gate, &options, &f.scope(), deadline()).await;
    let capture = capture.map_err(|e| anyhow::anyhow!("{e:?}"))?;
    ensure!(capture.pre.version == f.version(&pool).await?);
    f.bump(&pool).await?;
    let outcome = capture.still(&gate, &options, &f.scope(), deadline(), valid).await;
    ensure!(
        outcome == AttemptOutcome::Unqualified(UnqualifiedReason::VersionChanged),
        "{outcome:?}"
    );
    Ok(())
}

/// After pre: a version change, an occurrence or (crash-points) a pending
/// rise refuses at `still`; an unbound or clear slot passes.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn capture_still_refuses_a_version_or_marks_change(pool: PgPool) -> Result<()> {
    use UnqualifiedReason as U;
    let options = pool.connect_options();
    let f = Fixture::new(&pool).await?;
    let unbound = gate(&f.venue);
    let passed = still_after(&f, &options, &unbound, || ()).await?;
    ensure!(passed == AttemptOutcome::Qualified(interval()), "{passed:?}");
    let occurred = still_after(&f, &options, &unbound, || {
        let _ = unbound.record(IncidentReason::UncertainOutcome);
    })
    .await?;
    ensure!(occurred == AttemptOutcome::Unqualified(U::GenerationChanged), "{occurred:?}");
    let capture = Capture::before(&gate(&f.venue), &options, &f.scope(), deadline()).await;
    let capture = capture.map_err(|e| anyhow::anyhow!("{e:?}"))?;
    f.bump(&pool).await?;
    let moved = capture.still(&gate(&f.venue), &options, &f.scope(), deadline(), valid).await;
    ensure!(moved == AttemptOutcome::Unqualified(U::VersionChanged), "{moved:?}");
    #[cfg(feature = "crash-points")]
    {
        let (gate, owner) = pending::bound(&f.venue);
        let clear = still_after(&f, &options, &gate, || ()).await?;
        ensure!(clear == AttemptOutcome::Qualified(interval()), "clear: {clear:?}");
        let mut ticket = None;
        let risen = still_after(&f, &options, &gate, || ticket = pending::rise(&owner)).await?;
        ensure!(ticket.is_some(), "issued");
        ensure!(risen == AttemptOutcome::Unqualified(U::PendingEvidence), "{risen:?}");
    }
    Ok(())
}

/// The ACCOUNT receipt's revalidation runs after the post and only refuses:
/// a sample rotated before it never qualifies the old capture.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn later_sample_never_qualifies_old_capture(pool: PgPool) -> Result<()> {
    let f = Fixture::new(&pool).await?;
    let gate = gate(&f.venue);
    let (proxy, options) = proxied(&pool).await?;
    let capture = Capture::before(&gate, &options, &f.scope(), deadline()).await;
    let capture = capture.map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let at_pre = proxy.stats().statements;
    let mut seen = None;
    let rotated = || {
        seen = Some(proxy.stats().statements);
        ClockOutcome::Invalid
    };
    let outcome = capture.still(&gate, &options, &f.scope(), deadline(), rotated).await;
    ensure!(outcome == AttemptOutcome::Unqualified(UnqualifiedReason::Clock), "{outcome:?}");
    ensure!(seen == Some(at_pre + 1), "revalidated after the post: {seen:?} {at_pre}");
    Ok(())
}

/// A2 (F4): the marks are read before the pre statement. With the pre held
/// on a table lock, an invalidator moves the invalidity generation and leaves
/// nothing pending: an occurrence, or (crash-points) a pending rise
/// acknowledged at once. Both captures then read the same pending state, so
/// only the generation can refuse, and only marks read before pre see it.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_pending_rise_between_marks_and_pre_unqualifies(pool: PgPool) -> Result<()> {
    let f = Fixture::new(&pool).await?;
    let occurrence = gate(&f.venue);
    between_marks_and_pre(&pool, &f, &occurrence, || {
        let _ = occurrence.record(IncidentReason::UncertainOutcome);
    })
    .await?;
    #[cfg(feature = "crash-points")]
    {
        let (gate, owner) = pending::bound(&f.venue);
        between_marks_and_pre(&pool, &f, &gate, || {
            let ticket = pending::rise(&owner).expect("issued");
            assert!(owner.acknowledge(ticket), "acknowledged");
        })
        .await?;
    }
    Ok(())
}

async fn between_marks_and_pre(
    pool: &PgPool,
    f: &Fixture,
    gate: &OperationGate,
    invalidate: impl FnOnce(),
) -> Result<()> {
    let options = pool.connect_options();
    let mut lock = pool.begin().await?;
    sqlx::query("LOCK TABLE public.accounting_state IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await?;
    let hook = async {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let waiting: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE '%AS uid_bound%'")
                    .fetch_one(pool)
                    .await?;
                if waiting == 1 {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await??;
        invalidate();
        lock.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let scope = f.scope();
    let (capture, hooked) = tokio::join!(Capture::before(gate, &options, &scope, deadline()), hook);
    hooked?;
    let capture = capture.map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let now = gate.invalidity_marks();
    ensure!(
        capture.marks.pending == now.pending && !now.pending.blocks_publication(),
        "{now:?}"
    );
    ensure!(now.generation == capture.marks.generation + 1, "{:?} {now:?}", capture.marks);
    let outcome = capture.still(gate, &options, &f.scope(), deadline(), valid).await;
    let refused = AttemptOutcome::Unqualified(UnqualifiedReason::GenerationChanged);
    ensure!(outcome == refused, "{outcome:?}");
    Ok(())
}

/// A13: 8k-2's pre reader holds at most `PRE_ROW_CAP + 1` rows. With 200
/// candidate intents the server returns 65 rows, refused as Cap before any
/// is decoded; 63 intents (64 rows) still decode.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_pre_read_returns_at_most_cap_plus_one_rows(pool: PgPool) -> Result<()> {
    let f = Fixture::new(&pool).await?;
    let (generation, audit) = (Uuid::now_v7(), Uuid::now_v7());
    sqlx::query("INSERT INTO spot_order_set_generation (tenant_id,venue_id,account_scope,generation_id,process_epoch,source_audit_id,accounting_version,position_hints_complete) VALUES ($1,'binance:spot',$2,$3,$4,$5,0,true)")
        .bind(f.tenant).bind(&f.scope).bind(generation).bind(f.epoch).bind(audit)
        .execute(&pool).await?;
    sqlx::query("INSERT INTO order_intents (intent_id,tenant_id,venue_id,account_scope,client_order_id,kind,params,created_at)
        SELECT gen_random_uuid(),$1,'binance:spot',$2,'cap-'||lpad(n::text,4,'0'),'entry','{}',now() FROM generate_series(1,200) n")
        .bind(f.tenant).bind(&f.scope).execute(&pool).await?;
    let scope = DetectorScope {
        expected: ExpectedGeneration {
            generation_id: generation,
            source_audit_id: audit,
            ..f.scope().detector.expected
        },
        ..f.scope().detector
    };
    let (proxy, options) = proxied(&pool).await?;
    let read = read_pre(&options, scope, deadline()).await;
    ensure!(read == Err(PreRefusal::Cap), "{read:?}");
    let rows = proxy.data_rows();
    ensure!(rows == 65, "data rows returned: {rows}");
    for (keep, expected) in [(64, Err(PreRefusal::Cap)), (63, Ok(63))] {
        sqlx::query("DELETE FROM order_intents WHERE account_scope=$1 AND client_order_id > 'cap-'||lpad($2::text,4,'0')")
            .bind(&f.scope).bind(keep).execute(&pool).await?;
        let read = read_pre(&pool.connect_options(), scope, deadline()).await;
        ensure!(read.map(|pre| pre.intents.len()) == expected, "{keep}");
    }
    // The statement's own bound, and none decoded: the cap is refused in
    // the connection owner, which never decodes; `read_pre` decodes after it.
    let pre = include_str!("btc_partition.sql");
    ensure!(pre.trim_end().ends_with(&format!("LIMIT {}", PRE_ROW_CAP + 1)));
    let source = include_str!("snapshot.rs");
    let cap = source.find("if rows.len() > PRE_ROW_CAP").context("cap check")?;
    let owner = source.find("async fn fetch(").context("owner")?;
    let decoded = source.find("    decode(&rows)").context("decode")?;
    ensure!(owner < cap && !source[owner..cap].contains("\n}\n") && decoded < owner);
    println!("PRE_CAP data_rows={rows} cap={PRE_ROW_CAP}");
    Ok(())
}

/// [AE] The non-trading statement at 8l's §7.2 cardinality (200 legs, half
/// closed, 2,000 intents and 1,000 venue orders in another scope of the
/// tenant): EXPLAIN (ANALYZE, BUFFERS) and a max of 20 runs, each far
/// inside 1 s, for the empty scope and for the full one.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_non_trading_statement_stays_within_its_bound(pool: PgPool) -> Result<()> {
    let f = Fixture::new(&pool).await?;
    let full = format!("{}-full", f.scope);
    let (tenant, scope) = (f.tenant, &full);
    sqlx::raw_sql(&format!("
        CREATE TEMP TABLE g AS SELECT n, ('10000000-0000-0000-0000-'||lpad(n::text,12,'0'))::uuid AS p,
            ('20000000-0000-0000-0000-'||lpad(n::text,12,'0'))::uuid AS a, n % 2 = 0 AS closed
            FROM generate_series(1,200) n;
        INSERT INTO leg_routes SELECT p,'{tenant}','binance:spot','{scope}','2026-10-01T00:00:00Z' FROM g;
        INSERT INTO balance_leg_admissions (entry_intent_id,position_id,tenant_id,venue_id,account_scope,symbol,decided_month,taker_bps,gap_bps,notional_margin_bps,min_notional,lot_step,fee_asset_policy,envelope_source,envelope_as_of,envelope_hash,planned_qty,requested_qty,reference_price,remainder_reserve,admission_charge,initial_trigger,created_at)
            SELECT a,p,'{tenant}','binance:spot','{scope}','BTCUSDT','2026-10-01',10,10,2,5,0.00001,'base','fixture rules','2026-10-01T00:00:00Z','fixture-hash',1,1,100,0.1,1,90,'2026-10-01T00:00:00Z' FROM g;
        INSERT INTO balance_legs (position_id,tenant_id,venue_id,account_scope,symbol,admission_intent_id,decided_month,target_trigger,gross_qty,acquisition_cost,base_commission,base_commission_final,executable_qty,consumed_cum,created_at,closed_at)
            SELECT p,'{tenant}','binance:spot','{scope}','BTCUSDT',a,'2026-10-01',90,1,100,0.001,true,0.9,
                   CASE WHEN closed THEN 0.9 ELSE 0 END,'2026-10-01T00:00:00Z',CASE WHEN closed THEN timestamptz '2026-10-20T00:00:00Z' END FROM g;
        CREATE TEMP TABLE j AS SELECT g.p, k, ('30000000-0000-0000-'||lpad(g.n::text,4,'0')||'-'||lpad(k::text,12,'0'))::uuid AS i
            FROM g, generate_series(1,10) k;
        INSERT INTO order_intents (intent_id,tenant_id,venue_id,account_scope,client_order_id,position_id,kind,params,venue_outcome,created_at)
            SELECT i,'{tenant}','binance:spot','{scope}',i::text,p,CASE WHEN k=1 THEN 'entry' WHEN k<=5 THEN 'protection' ELSE 'cancel' END,
                   '{{}}','success','2026-10-02T00:00:00Z' FROM j;
        INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,last_client_order_id,owner,intent_id,position_id,kind,side,order_type,orig_qty,stop_price,status,phase,executed_cum,fills_qty,last_checked_at,live_seen_at,terminal_seen_at)
            SELECT 'binance:spot','{scope}','BTCUSDT',(2000000000+row_number() OVER ())::text,'{tenant}',i::text,i::text,'leg',i,p,
                   CASE WHEN k=1 THEN 'entry' ELSE 'stop' END,CASE WHEN k=1 THEN 'BUY' ELSE 'SELL' END,'MARKET',1,
                   CASE WHEN k>1 THEN 90 END,'FILLED','terminal',1,1,'2026-10-03T00:00:00Z','2026-10-02T00:00:00Z','2026-10-03T00:00:00Z' FROM j WHERE k<=5;
        ANALYZE;"))
    .execute(&pool)
    .await?;
    let counts: (i64, i64, i64) = sqlx::query_as("SELECT (SELECT count(*) FROM balance_legs), (SELECT count(*) FROM order_intents), (SELECT count(*) FROM venue_orders)")
        .fetch_one(&pool).await?;
    ensure!(counts == (200, 2000, 1000), "{counts:?}");
    let explain = format!("EXPLAIN (ANALYZE, BUFFERS)\n{NON_TRADING}");
    for (label, account_scope) in [("empty", f.scope.as_str()), ("full", full.as_str())] {
        let plan = non_trading(&explain, &f, account_scope).fetch_all(&pool).await?;
        let plan: Vec<String> = plan.iter().map(|row| row.get(0)).collect();
        for line in &plan {
            println!("NON_TRADING_BOUND {label} {line}");
        }
        let mut max = Duration::ZERO;
        for _ in 0..20 {
            let at = std::time::Instant::now();
            non_trading(NON_TRADING, &f, account_scope).fetch_one(&pool).await?;
            max = max.max(at.elapsed());
        }
        println!("NON_TRADING_BOUND {label} max_ms={:.3}", max.as_secs_f64() * 1e3);
        ensure!(max < Duration::from_secs(1), "{label}: {max:?}");
    }
    let empty = read_non_trading(&pool.connect_options(), &f.scope(), None, deadline()).await;
    ensure!(empty == Ok(0), "{empty:?}");
    let full_scope = f.scope_as(&full, UID);
    let full_read = read_non_trading(&pool.connect_options(), &full_scope, None, deadline()).await;
    ensure!(full_read == Err(PreRefusal::Scope), "unbound scope: {full_read:?}");
    Ok(())
}

/// The gate's pending slot, as the composition binds it (crash-points).
#[cfg(feature = "crash-points")]
mod pending {
    use robson_domain::OrderSide;
    use robson_exec::{
        clock_records::RawClockCapture,
        gate::{
            EpochView, PendingExecutionEvidence, PendingExecutionOwner,
            PendingExecutionRegistration, PendingExecutionTicket,
        },
        venue::{OrderPhase, VenueOrderRecord},
        venue_clock::ClockDomain,
    };
    use rust_decimal::Decimal;

    use super::*;

    const EPOCH: Uuid = Uuid::from_u128(0xe9);

    pub(super) fn bound(venue: &VenueId) -> (Arc<OperationGate>, PendingExecutionOwner) {
        let gate = gate(venue);
        gate.begin_epoch(EpochView { epoch_seq: 7, unclean_reason: None }, None, Vec::new());
        let owner = gate.bind_pending_execution(EPOCH).expect("binds once");
        (gate, owner)
    }

    /// One retained rise of native evidence (the gate's own rules).
    pub(super) fn rise(owner: &PendingExecutionOwner) -> Option<PendingExecutionTicket> {
        let domain = ClockDomain::new(Uuid::from_u128(0xb0), 0, 0).ok()?;
        let at = |second: i64| RawClockCapture {
            epoch: EPOCH,
            wall_seconds: second,
            wall_nanoseconds: 0,
            domain,
            before_ns: i128::from(second) * 1_000_000_000,
            after_ns: i128::from(second) * 1_000_000_000 + 1,
        };
        let executed = Decimal::new(25, 2);
        let evidence = PendingExecutionEvidence {
            sample: Uuid::from_u128(0x5a),
            send: at(100),
            receive: at(101),
            executed,
        };
        let record = VenueOrderRecord {
            exchange_order_id: "1".into(),
            client_order_id: "local".into(),
            orig_client_order_id: None,
            symbol: "BTCUSDT".into(),
            side: OrderSide::Sell,
            order_type: "MARKET".into(),
            protection_kind: None,
            status: "PARTIALLY_FILLED".into(),
            phase: OrderPhase::Live,
            orig_qty: Decimal::ONE,
            executed_qty: executed,
            cumulative_quote_qty: None,
            stop_price: None,
            expiry_reason: None,
            transact_time_ms: None,
            time_ms: None,
            update_time_ms: None,
            working_time_ms: None,
        };
        match owner.register(evidence, Arc::new(record)) {
            PendingExecutionRegistration::Issued(ticket) => Some(ticket),
            _ => None,
        }
    }
}

// 8k-3b (PLAN-r2 §6.2, §6.3, §8): the production attempt and scan over a
// scripted inventory port, on the non-trading statement in PostgreSQL.

/// One scripted triple: a failure after `sent` handoffs, or an answer
/// holding `btc` free whose ACCOUNT receipt is the `n`-th; `bump` moves the
/// accounting version while the triple is in flight.
enum Step {
    Fail(u8, ReadFailure),
    Answer { btc: &'static str, bump: bool },
}

struct Scripted<'a> {
    pool: &'a PgPool,
    f: &'a Fixture,
    script: std::collections::VecDeque<Step>,
    hold: Duration,
    calls: u32,
    handed_off: u32,
    entered: Vec<std::time::Instant>,
    arrived: Vec<std::time::Instant>,
    /// Sessions of the scan's application name seen during each triple:
    /// (connected, busy or in a transaction).
    sessions: Vec<(i64, i64)>,
    receipts: Vec<AccountReceipt>,
    /// What the receipt's revalidation after the post answers.
    valid: bool,
    /// 8k-3c: the receipts' sample, USDT total, locked BTC, and the triple's
    /// open orders and lists as the venue's JSON.
    sample: Uuid,
    usdt: &'static str,
    locked: &'static str,
    orders: serde_json::Value,
    lists: serde_json::Value,
    /// 8k-3c: awaited once in the first triple, at its start or (true) its
    /// end.
    hook: Option<(bool, Hook<'a>)>,
}

/// 8k-3c: a future the scripted port awaits once.
type Hook<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>>;

impl<'a> Scripted<'a> {
    fn new(pool: &'a PgPool, f: &'a Fixture, script: Vec<Step>) -> Self {
        Self {
            pool,
            f,
            script: script.into(),
            hold: Duration::ZERO,
            calls: 0,
            handed_off: 0,
            entered: Vec::new(),
            arrived: Vec::new(),
            sessions: Vec::new(),
            receipts: Vec::new(),
            valid: true,
            sample: Uuid::from_u128(0x5a),
            usdt: "1000",
            locked: "0",
            orders: serde_json::json!([]),
            lists: serde_json::json!([]),
            hook: None,
        }
    }

    fn receipt(&self, btc: &str) -> Result<AccountReceipt> {
        let n = i64::from(self.calls);
        let domain = robson_exec::venue_clock::ClockDomain::new(Uuid::from_u128(0xb0), 0, 0)
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let at = |second: i64, tick: i128| robson_exec::clock_records::RawClockCapture {
            epoch: self.f.epoch,
            wall_seconds: second,
            wall_nanoseconds: 0,
            domain,
            before_ns: tick,
            after_ns: tick + 1,
        };
        let body = serde_json::json!({
            "uid": 4242, "canTrade": true, "accountType": "SPOT", "permissions": ["SPOT"],
            "balances": [
                {"asset": "USDT", "free": self.usdt, "locked": "0"},
                {"asset": "BTC", "free": btc, "locked": self.locked},
            ],
        });
        Ok(AccountReceipt {
            sample: Some((self.sample, 2)),
            send: at(1_794_614_400 + 10 * n, i128::from(n) * 100),
            receive: at(1_794_614_401 + 10 * n, i128::from(n) * 100 + 50),
            body: serde_json::from_value(body)?,
        })
    }
}

impl InventoryReads for Scripted<'_> {
    async fn triple(&mut self, _deadline: Instant) -> (u8, Result<Triple, ReadFailure>) {
        self.calls += 1;
        self.entered.push(std::time::Instant::now());
        let sessions = sqlx::query_as("SELECT count(*), count(*) FILTER (WHERE state <> 'idle' OR xact_start IS NOT NULL) FROM pg_stat_activity WHERE application_name = '8k3b-scan'")
            .fetch_one(self.pool)
            .await
            .expect("activity");
        self.sessions.push(sessions);
        if matches!(self.hook, Some((false, _))) {
            self.hook.take().expect("a hook").1.await;
        }
        tokio::time::sleep(self.hold).await;
        let step = self.script.pop_front().expect("a scripted triple");
        let (sent, answer) = match step {
            Step::Fail(sent, failure) => (sent, Err(failure)),
            Step::Answer { btc, bump } => {
                if bump {
                    self.f.bump(self.pool).await.expect("bump");
                }
                let receipt = self.receipt(btc).expect("receipt");
                self.receipts.push(receipt.clone());
                let triple = Triple {
                    account: receipt,
                    orders: serde_json::from_value(self.orders.clone()).expect("orders"),
                    lists: serde_json::from_value(self.lists.clone()).expect("lists"),
                };
                (3, Ok(triple))
            },
        };
        if let Some((true, _)) = self.hook {
            self.hook.take().expect("a hook").1.await;
        }
        self.handed_off += u32::from(sent);
        self.arrived.push(std::time::Instant::now());
        (sent, answer)
    }

    fn still_valid(&self, _: &AccountReceipt) -> bool {
        self.valid
    }
}

/// The scan's own sessions are recognizable in `pg_stat_activity`.
fn scan_options(options: &PgConnectOptions) -> PgConnectOptions {
    options.clone().application_name("8k3b-scan")
}

/// B3: at most three attempts, whatever the port keeps answering.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_scan_makes_at_most_three_attempts(pool: PgPool) -> Result<()> {
    let f = Fixture::new(&pool).await?;
    let gate = gate(&f.venue);
    let failures = (0..5).map(|_| Step::Fail(1, ReadFailure::Venue)).collect();
    let mut reads = Scripted::new(&pool, &f, failures);
    let s = scan_non_trading(&mut reads, &gate, &pool.connect_options(), &f.scope()).await;
    let s = s.context("one attempt")?;
    ensure!((s.outcome.attempts, reads.calls) == (3, 3), "{s:?}");
    ensure!(s.verdict == BaseVerdict::Unqualified(UnqualifiedReason::Venue) && s.cash.is_none());
    ensure!(
        s.outcome.cost == ScanCost { sql: 3, http: 3, weight: 60 },
        "{:?}",
        s.outcome.cost
    );
    Ok(())
}

/// B2: every attempt's prefix is counted and nothing resets the counters;
/// SQL and connections by proxy, handoffs by the port, equal the model; every
/// connection the scan opened is closed when it returns.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn scan_cost_counts_all_three_attempts_and_cleanup(pool: PgPool) -> Result<()> {
    let f = Fixture::new(&pool).await?;
    let gate = gate(&f.venue);
    let (proxy, options) = proxied(&pool).await?;
    let script = vec![
        Step::Fail(2, ReadFailure::Venue),
        Step::Fail(1, ReadFailure::Clock),
        Step::Answer { btc: "0", bump: false },
    ];
    let mut reads = Scripted::new(&pool, &f, script);
    let s = scan_non_trading(&mut reads, &gate, &options, &f.scope()).await;
    let s = s.context("one attempt")?;
    // 1 + 1 + 2 SQL, 2 + 1 + 3 requests, 26 + 20 + 32 weight.
    ensure!(
        s.outcome.cost == ScanCost { sql: 4, http: 6, weight: 78 },
        "{:?}",
        s.outcome.cost
    );
    let stats = proxy.stats();
    ensure!(
        (stats.statements, stats.connections, reads.handoffs()) == (4, 4, 6),
        "{stats:?}"
    );
    ensure!(matches!(s.verdict, BaseVerdict::Clean { .. }) && s.cash.is_some(), "{s:?}");
    tokio::time::timeout(Duration::from_secs(5), async {
        while proxy.closed_relays() < 4 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("every scan connection closed")?;
    println!("SCAN_8K3B case=cost attempts=3 sql=4 http=6 weight=78 connections_closed=4");
    Ok(())
}

impl Scripted<'_> {
    fn handoffs(&self) -> u64 {
        u64::from(self.handed_off)
    }
}

/// B4: a read refused before any send ends the scan: one pre statement, no
/// request, no weight. The same refusal after a handoff is a venue failure
/// and retries.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_read_refused_before_any_send_ends_the_scan(pool: PgPool) -> Result<()> {
    let f = Fixture::new(&pool).await?;
    let gate = gate(&f.venue);
    let (proxy, options) = proxied(&pool).await?;
    let deferred = (0..3).map(|_| Step::Fail(0, ReadFailure::Deferred)).collect();
    let mut reads = Scripted::new(&pool, &f, deferred);
    let s = scan_non_trading(&mut reads, &gate, &options, &f.scope()).await;
    let s = s.context("one attempt")?;
    ensure!(s.verdict == BaseVerdict::Unqualified(UnqualifiedReason::Deferred), "{s:?}");
    ensure!(
        (s.outcome.attempts, reads.calls, proxy.stats().statements) == (1, 1, 1),
        "{s:?}"
    );
    ensure!(
        s.outcome.cost == ScanCost { sql: 1, http: 0, weight: 0 },
        "{:?}",
        s.outcome.cost
    );
    let sent = vec![Step::Fail(1, ReadFailure::Deferred), Step::Answer {
        btc: "0",
        bump: false,
    }];
    let mut reads = Scripted::new(&pool, &f, sent);
    let s = scan_non_trading(&mut reads, &gate, &options, &f.scope()).await;
    let s = s.context("one attempt")?;
    ensure!(
        s.outcome.attempts == 2 && matches!(s.verdict, BaseVerdict::Clean { .. }),
        "{s:?}"
    );
    Ok(())
}

/// B1: only the last attempt is classified, on its own bodies; an
/// unqualified last attempt concludes nothing, whatever came before.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn an_unqualified_last_attempt_concludes_nothing(pool: PgPool) -> Result<()> {
    let f = Fixture::new(&pool).await?;
    let gate = gate(&f.venue);
    let options = pool.connect_options();
    // Three full triples, each with a ledger write in flight.
    let moved = (0..3).map(|_| Step::Answer { btc: "0", bump: true }).collect();
    let mut reads = Scripted::new(&pool, &f, moved);
    let s = scan_non_trading(&mut reads, &gate, &options, &f.scope()).await;
    let s = s.context("one attempt")?;
    ensure!(
        s.verdict == BaseVerdict::Unqualified(UnqualifiedReason::VersionChanged),
        "{s:?}"
    );
    ensure!(s.cash.is_none() && s.outcome.attempts == 3, "{s:?}");
    // An excess seen by a discarded attempt never reaches the verdict of the
    // qualified one, which concludes on its own receipt.
    let script = vec![Step::Answer { btc: "0.5", bump: true }, Step::Answer {
        btc: "0",
        bump: false,
    }];
    let mut reads = Scripted::new(&pool, &f, script);
    let s = scan_non_trading(&mut reads, &gate, &options, &f.scope()).await;
    let s = s.context("one attempt")?;
    let last = AccountReading::from_receipt(&reads.receipts[1], &f.scope())
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    ensure!(s.verdict == BaseVerdict::Clean { interval: last.interval }, "{s:?}");
    let cash = s.cash.context("the writer's input")?;
    ensure!(
        (cash.version, &cash.verdict) == (f.version(&pool).await?, &s.verdict),
        "{cash:?}"
    );
    Ok(())
}

/// The ACCOUNT receipt's revalidation after the post refuses: a receipt
/// that no longer validates never qualifies, and is retried like any clock
/// refusal.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_receipt_failing_revalidation_never_qualifies(pool: PgPool) -> Result<()> {
    let f = Fixture::new(&pool).await?;
    let gate = gate(&f.venue);
    let answers = (0..3).map(|_| Step::Answer { btc: "0", bump: false }).collect();
    let mut reads = Scripted::new(&pool, &f, answers);
    reads.valid = false;
    let s = scan_non_trading(&mut reads, &gate, &pool.connect_options(), &f.scope()).await;
    let s = s.context("one attempt")?;
    ensure!(s.verdict == BaseVerdict::Unqualified(UnqualifiedReason::Clock), "{s:?}");
    ensure!(s.cash.is_none() && s.outcome.attempts == 3, "{s:?}");
    ensure!(
        s.outcome.cost == ScanCost { sql: 6, http: 9, weight: 96 },
        "{:?}",
        s.outcome.cost
    );
    Ok(())
}

/// B5: the freshness floor is taken before the ACCOUNT request, so the
/// writer's 60 s bound counts from before the request, never from arrival.
/// The ACCOUNT response is held 300 ms here.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn publication_freshness_counts_from_before_the_account_request(pool: PgPool) -> Result<()> {
    let f = Fixture::new(&pool).await?;
    let gate = gate(&f.venue);
    let mut reads = Scripted::new(&pool, &f, vec![Step::Answer { btc: "0", bump: false }]);
    reads.hold = Duration::from_millis(300);
    let s = scan_non_trading(&mut reads, &gate, &pool.connect_options(), &f.scope()).await;
    let cash = s.context("one attempt")?.cash.context("the writer's input")?;
    let (entered, arrived) = (reads.entered[0], reads.arrived[0]);
    ensure!(cash.received <= entered, "the floor precedes the request");
    ensure!(arrived.duration_since(cash.received) >= Duration::from_millis(300));
    ensure!(cash.received.elapsed() > arrived.elapsed(), "age counted from the floor");
    Ok(())
}

/// Nothing is held across the inventory: while each triple is in flight, no
/// session of the scan is busy or inside a transaction; once the scan has
/// returned, none of its sessions remains.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_scan_holds_nothing_across_the_inventory(pool: PgPool) -> Result<()> {
    let f = Fixture::new(&pool).await?;
    let gate = gate(&f.venue);
    let options = scan_options(&pool.connect_options());
    let script = vec![Step::Answer { btc: "0", bump: true }, Step::Answer {
        btc: "0",
        bump: false,
    }];
    let mut reads = Scripted::new(&pool, &f, script);
    reads.hold = Duration::from_millis(200);
    let s = scan_non_trading(&mut reads, &gate, &options, &f.scope()).await;
    ensure!(s.context("one attempt")?.outcome.attempts == 2);
    ensure!(reads.sessions.iter().all(|(_, busy)| *busy == 0), "{:?}", reads.sessions);
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let open: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE application_name = '8k3b-scan'",
            )
            .fetch_one(&pool)
            .await?;
            if open == 0 {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    closed.await.context("every scan session closed")??;
    println!("SCAN_8K3B case=holds-nothing sessions_during_triples={:?}", reads.sessions);
    Ok(())
}

// 8k-3c (PLAN-r2 §6.4, §6.5, §8): the route of every scan's result.
mod routing;

/// 8l-6d1 (v16 §3.10): the pre statement reads W_pool, the operated pair's
/// written-off pool, as one exact sum of its closed legs' dust rows on their
/// full key, and counts a closed leg with no dust row and an open leg with
/// one. Closed legs of another scope, symbol or tenant never count. 200
/// closed legs still return one header row: no cap. Rows of other writers
/// are inserted under `session_replication_role = replica`.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_pre_read_pools_written_off_legs(pool: PgPool) -> Result<()> {
    let f = Fixture::new(&pool).await?;
    let other = Fixture::new(&pool).await?;
    let (generation, audit) = (Uuid::now_v7(), Uuid::now_v7());
    sqlx::query("INSERT INTO spot_order_set_generation (tenant_id,venue_id,account_scope,generation_id,process_epoch,source_audit_id,accounting_version,position_hints_complete) VALUES ($1,'binance:spot',$2,$3,$4,$5,0,true)")
        .bind(f.tenant).bind(&f.scope).bind(generation).bind(f.epoch).bind(audit)
        .execute(&pool).await?;
    let scope = DetectorScope {
        expected: ExpectedGeneration {
            generation_id: generation,
            source_audit_id: audit,
            ..f.scope().detector.expected
        },
        ..f.scope().detector
    };
    // A closed leg with its dust row W = D + R (`None`: no dust row), or an
    // open one with a dust row.
    let leg = |tenant: Uuid, scope: &str, symbol: &str, closed: bool, pooled: Option<&str>| {
        let position = Uuid::now_v7();
        let closed_at = if closed {
            "'2026-11-20T00:00:00Z'"
        } else {
            "NULL"
        };
        let mut sql = format!(
            "INSERT INTO balance_legs (position_id,tenant_id,venue_id,account_scope,symbol,admission_intent_id,decided_month,target_trigger,gross_qty,acquisition_cost,base_commission,base_commission_final,executable_qty,consumed_cum,created_at,closed_at)
             VALUES ('{position}','{tenant}','binance:spot','{scope}','{symbol}',gen_random_uuid(),'2026-11-01',90,1,100,0.001,true,0.9,0.9,'2026-11-01T00:00:00Z',{closed_at});"
        );
        if let Some(pooled) = pooled {
            sql.push_str(&format!(
                "INSERT INTO dust_ledger (position_id,tenant_id,venue_id,account_scope,symbol,entry_dust,write_off,pooled,close_at,last_fill_at)
                 VALUES ('{position}','{tenant}','binance:spot','{scope}','{symbol}',{pooled},0,{pooled},'2026-11-20T00:00:00Z','2026-11-19T00:00:00Z');"
            ));
        }
        sql
    };
    let replica = |sql: String| {
        let pool = pool.clone();
        async move {
            let mut tx = pool.begin().await?;
            sqlx::query("SET LOCAL session_replication_role = replica")
                .execute(&mut *tx)
                .await?;
            sqlx::raw_sql(&sql).execute(&mut *tx).await?;
            tx.commit().await?;
            anyhow::Ok(())
        }
    };
    let other_scope = format!("{}-other", f.scope);
    replica(
        [
            leg(f.tenant, &f.scope, "BTCUSDT", true, Some("0.00007989")),
            leg(f.tenant, &f.scope, "BTCUSDT", true, Some("0.9")),
            leg(f.tenant, &f.scope, "BTCUSDT", true, Some("0.00000999")),
            leg(f.tenant, &other_scope, "BTCUSDT", true, Some("5")),
            leg(f.tenant, &f.scope, "ETHUSDT", true, Some("7")),
            leg(other.tenant, &f.scope, "BTCUSDT", true, Some("11")),
        ]
        .concat(),
    )
    .await?;
    let pre = read_pre(&pool.connect_options(), scope, deadline()).await;
    let pooled = pre
        .as_ref()
        .map(|p| (p.w_pool, p.w_pool_unfit, p.unpooled_closed, p.pooled_open, p.legs.len()));
    ensure!(pooled == Ok((dec!(0.90008988), false, 0, 0, 0)), "{pooled:?}");

    // A closed leg of the pair with no dust row, and an open one with a dust
    // row, are counted for the classifier to refuse.
    replica(
        [
            leg(f.tenant, &f.scope, "BTCUSDT", true, None),
            leg(f.tenant, &f.scope, "BTCUSDT", false, Some("0.1")),
        ]
        .concat(),
    )
    .await?;
    let pre = read_pre(&pool.connect_options(), scope, deadline()).await;
    let pooled = pre.as_ref().map(|p| (p.w_pool, p.unpooled_closed, p.pooled_open));
    ensure!(pooled == Ok((dec!(0.90008988), 1, 1)), "{pooled:?}");

    // 200 closed pooled legs: one header row, no cap.
    // The two broken legs go (immutable rows, so under replica), then 200
    // closed pooled legs come.
    replica(format!(
        "DELETE FROM dust_ledger WHERE account_scope='{0}' AND pooled=0.1;
         DELETE FROM balance_legs WHERE account_scope='{0}' AND position_id NOT IN (SELECT position_id FROM dust_ledger);",
        f.scope
    ))
    .await?;
    replica(
        (0..200)
            .map(|_| leg(f.tenant, &f.scope, "BTCUSDT", true, Some("0.00000001")))
            .collect::<String>(),
    )
    .await?;
    let pre = read_pre(&pool.connect_options(), scope, deadline()).await;
    let pooled = pre.as_ref().map(|p| (p.w_pool, p.unpooled_closed, p.pooled_open));
    ensure!(pooled == Ok((dec!(0.90009188), 0, 0)), "{pooled:?}");
    Ok(())
}

/// A generation of `f`'s scope, as the order-set owner installs it, and the
/// detector scope bound to it.
async fn installed(pool: &PgPool, f: &Fixture) -> Result<(Uuid, Uuid)> {
    let (generation, audit) = (Uuid::now_v7(), Uuid::now_v7());
    sqlx::query("INSERT INTO spot_order_set_generation (tenant_id,venue_id,account_scope,generation_id,process_epoch,source_audit_id,accounting_version,position_hints_complete) VALUES ($1,'binance:spot',$2,$3,$4,$5,0,true)")
        .bind(f.tenant).bind(&f.scope).bind(generation).bind(f.epoch).bind(audit)
        .execute(pool).await?;
    Ok((generation, audit))
}

fn bound_to(f: &Fixture, (generation, audit): (Uuid, Uuid)) -> DetectorScope<'_> {
    DetectorScope {
        expected: ExpectedGeneration {
            generation_id: generation,
            source_audit_id: audit,
            ..f.scope().detector.expected
        },
        ..f.scope().detector
    }
}

/// Rows of other writers, under `session_replication_role = replica`.
async fn replica(pool: &PgPool, sql: &str) -> Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    sqlx::raw_sql(sql).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

fn holding(btc: Decimal) -> robson_connectors::binance::spot::SpotAccount {
    robson_connectors::binance::spot::SpotAccount {
        uid: 4242,
        can_trade: true,
        account_type: "SPOT".into(),
        permissions: vec!["SPOT".into()],
        balances: vec![robson_connectors::binance::spot::SpotAccountBalance {
            asset: "BTC".into(),
            free: btc,
            locked: Decimal::ZERO,
        }],
    }
}

/// The ACCOUNT-only classification of the scope's pre read at `btc` held.
async fn judged(pool: &PgPool, scope: DetectorScope<'_>, btc: Decimal) -> Result<Classification> {
    let pre = read_pre(&pool.connect_options(), scope, deadline())
        .await
        .map_err(|refusal| anyhow::anyhow!("{refusal:?}"))?;
    Ok(classify_account(
        &ScanScope { detector: scope, quote_asset: "USDT" },
        &pre,
        &holding(btc),
    ))
}

/// A closed leg proven never to have executed (no partition, nothing
/// consumed, one current entry, terminal with nothing executed, no fill)
/// counts nowhere and classifies Clean at zero holdings; each variant that
/// breaks the proof is a closed leg without a write-off record.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_closed_never_executed_leg_counts_nowhere(pool: PgPool) -> Result<()> {
    // (name, entry phase, entry executed, a fill on it, an entry order at all)
    let cases = [
        ("proven", "terminal", 0, false, true, 0),
        ("a fill", "terminal", 0, true, true, 1),
        ("executed", "terminal", 1, false, true, 1),
        ("live entry", "live", 0, false, true, 1),
        ("no entry order", "terminal", 0, false, false, 1),
    ];
    for (name, phase, executed, fill, entry, unpooled) in cases {
        let f = Fixture::new(&pool).await?;
        let scope = bound_to(&f, installed(&pool, &f).await?);
        let (position, admission) = (Uuid::now_v7(), Uuid::now_v7());
        let terminal = if phase == "terminal" {
            "'2026-11-02T00:00:00Z'"
        } else {
            "NULL"
        };
        let (tenant, s) = (f.tenant, &f.scope);
        let mut sql = format!(
            "INSERT INTO balance_legs (position_id,tenant_id,venue_id,account_scope,symbol,admission_intent_id,decided_month,target_trigger,created_at,closed_at)
             VALUES ('{position}','{tenant}','binance:spot','{s}','BTCUSDT','{admission}','2026-11-01',90,'2026-11-01T00:00:00Z','2026-11-03T00:00:00Z');"
        );
        if entry {
            sql.push_str(&format!(
                "INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,last_client_order_id,owner,intent_id,position_id,kind,side,order_type,orig_qty,status,phase,executed_cum,fills_qty,last_checked_at,live_seen_at,terminal_seen_at)
                 VALUES ('binance:spot','{s}','BTCUSDT','9001','{tenant}','e-1','e-1','leg','{admission}','{position}','entry','BUY','LIMIT',1,'EXPIRED','{phase}',{executed},0,'2026-11-02T00:00:00Z','2026-11-01T00:00:00Z',{terminal});"
            ));
        }
        if fill {
            sql.push_str(&format!(
                "INSERT INTO order_fills VALUES ('binance:spot','{s}','BTCUSDT','91','9001','{tenant}',100,0.1,10,0,'BTC','2026-11-02T00:00:00Z','2026-11-02T00:00:00Z');"
            ));
        }
        replica(&pool, &sql).await?;
        let pre = read_pre(&pool.connect_options(), scope, deadline()).await;
        let counted = pre.as_ref().map(|p| (p.unpooled_closed, p.w_pool));
        ensure!(counted == Ok((unpooled, Decimal::ZERO)), "{name}: {counted:?}");
        let verdict = judged(&pool, scope, Decimal::ZERO).await?;
        let expected = if unpooled == 0 {
            Classification::Clean
        } else {
            Classification::Incomplete(IncompleteReason::ClosedLegWithoutWriteOff)
        };
        ensure!(verdict == expected, "{name}: {verdict:?}");
    }
    Ok(())
}

/// Two written-off pools that each fit a `Decimal` but whose exact sum does
/// not are flagged, never rounded, and conclude nothing.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn an_unfit_pool_is_flagged_not_rounded(pool: PgPool) -> Result<()> {
    let f = Fixture::new(&pool).await?;
    let scope = bound_to(&f, installed(&pool, &f).await?);
    let (tenant, s) = (f.tenant, &f.scope);
    let mut sql = String::new();
    for pooled in ["4", "4.0000000000000000000000000001"] {
        let position = Uuid::now_v7();
        sql.push_str(&format!(
            "INSERT INTO balance_legs (position_id,tenant_id,venue_id,account_scope,symbol,admission_intent_id,decided_month,target_trigger,gross_qty,acquisition_cost,base_commission,base_commission_final,executable_qty,consumed_cum,created_at,closed_at)
             VALUES ('{position}','{tenant}','binance:spot','{s}','BTCUSDT',gen_random_uuid(),'2026-11-01',90,{pooled},100,0,true,0,0,'2026-11-01T00:00:00Z','2026-11-20T00:00:00Z');
             INSERT INTO dust_ledger (position_id,tenant_id,venue_id,account_scope,symbol,entry_dust,write_off,pooled,close_at,last_fill_at)
             VALUES ('{position}','{tenant}','binance:spot','{s}','BTCUSDT',{pooled},0,{pooled},'2026-11-20T00:00:00Z','2026-11-19T00:00:00Z');"
        ));
    }
    replica(&pool, &sql).await?;
    let pre = read_pre(&pool.connect_options(), scope, deadline()).await;
    let flagged = pre.as_ref().map(|p| (p.w_pool_unfit, p.w_pool));
    ensure!(flagged == Ok((true, Decimal::ZERO)), "{flagged:?}");
    let verdict = judged(&pool, scope, dec!(8)).await?;
    ensure!(
        verdict == Classification::Incomplete(IncompleteReason::Unrepresentable),
        "{verdict:?}"
    );
    Ok(())
}

/// 200 closed legs, each written off with W 0.099, whose entry, protection
/// and exit intents link exactly to terminal orders, plus 64 cancels each with
/// a true terminal-target proof: the header alone comes back (no `Cap`) and
/// the scope is Clean at W_pool. One row that the classifier must judge, put
/// alone on such a history, is returned and judged.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn closed_histories_never_reach_the_cap(pool: PgPool) -> Result<()> {
    let w_pool = dec!(19.8);
    let cases: [(&str, &str, Option<IncompleteReason>); 7] = [
        ("clean", "", None),
        ("a client order id that differs",
         "UPDATE order_intents SET client_order_id = 'other' WHERE client_order_id = 'x-7' AND account_scope = '{scope}';",
         Some(IncompleteReason::AttributionContradiction)),
        ("a live sell",
         "UPDATE venue_orders SET phase = 'live', status = 'NEW', terminal_seen_at = NULL WHERE client_order_id = 'x-7' AND account_scope = '{scope}';",
         Some(IncompleteReason::InFlightOrder)),
        ("an exit with no venue order",
         "INSERT INTO order_intents (intent_id,tenant_id,venue_id,account_scope,client_order_id,position_id,kind,params,created_at)
          SELECT gen_random_uuid(),tenant_id,venue_id,account_scope,'x-lost',position_id,'exit','{}','2026-10-03T00:00:00Z' FROM order_intents WHERE client_order_id = 'x-7' AND account_scope = '{scope}';",
         Some(IncompleteReason::UncertainIntent)),
        ("an exit linked to a stop",
         "INSERT INTO order_intents (intent_id,tenant_id,venue_id,account_scope,client_order_id,position_id,kind,params,venue_outcome,created_at)
          SELECT '40000000-0000-0000-0000-000000000001',tenant_id,venue_id,account_scope,'x-stop',position_id,'exit','{}','success','2026-10-03T00:00:00Z' FROM order_intents WHERE client_order_id = 'x-7' AND account_scope = '{scope}';
          INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,last_client_order_id,owner,intent_id,position_id,kind,side,order_type,orig_qty,stop_price,status,phase,executed_cum,fills_qty,last_checked_at,live_seen_at,terminal_seen_at)
          SELECT venue_id,account_scope,symbol,'3999999999',tenant_id,'x-stop','x-stop','leg','40000000-0000-0000-0000-000000000001',position_id,'stop','SELL','STOP_LOSS_LIMIT',1,90,'EXPIRED','terminal',0,0,'2026-10-03T00:00:00Z','2026-10-02T00:00:00Z','2026-10-03T00:00:00Z' FROM venue_orders WHERE client_order_id = 'x-7' AND account_scope = '{scope}';",
         Some(IncompleteReason::AttributionContradiction)),
        ("a cancel of a live order",
         "UPDATE venue_orders SET phase = 'live', status = 'NEW', terminal_seen_at = NULL WHERE client_order_id = 'p-7' AND account_scope = '{scope}';",
         Some(IncompleteReason::UncertainCancel)),
        ("a cancel of another tenant's order",
         "UPDATE order_intents SET cancels_order_id = '3999999998' WHERE client_order_id = 'c-7' AND account_scope = '{scope}';
          INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,last_client_order_id,owner,side,order_type,orig_qty,status,phase,executed_cum,fills_qty,last_checked_at,live_seen_at,terminal_seen_at)
          SELECT venue_id,account_scope,symbol,'3999999998',gen_random_uuid(),'web-9','web-9','unauthored','SELL','LIMIT',1,'CANCELED','terminal',0,0,'2026-10-03T00:00:00Z','2026-10-02T00:00:00Z','2026-10-03T00:00:00Z' FROM venue_orders WHERE client_order_id = 'p-7' AND account_scope = '{scope}';",
         Some(IncompleteReason::UncertainCancel)),
    ];
    for (name, change, refused) in cases {
        let f = Fixture::new(&pool).await?;
        let scope = bound_to(&f, installed(&pool, &f).await?);
        let (tenant, s) = (f.tenant, &f.scope);
        let change = change.replace("{scope}", s);
        replica(&pool, &format!("
            CREATE TEMP TABLE h AS SELECT n, gen_random_uuid() AS p, gen_random_uuid() AS e, gen_random_uuid() AS pr,
                gen_random_uuid() AS x FROM generate_series(1,200) n;
            INSERT INTO balance_legs (position_id,tenant_id,venue_id,account_scope,symbol,admission_intent_id,decided_month,target_trigger,gross_qty,acquisition_cost,base_commission,base_commission_final,executable_qty,consumed_cum,created_at,closed_at)
                SELECT p,'{tenant}','binance:spot','{s}','BTCUSDT',e,'2026-10-01',90,1,100,0.001,true,0.9,0.9,'2026-10-01T00:00:00Z','2026-10-20T00:00:00Z' FROM h;
            INSERT INTO dust_ledger (position_id,tenant_id,venue_id,account_scope,symbol,entry_dust,write_off,pooled,close_at,last_fill_at)
                SELECT p,'{tenant}','binance:spot','{s}','BTCUSDT',0.099,0,0.099,'2026-10-20T00:00:00Z','2026-10-19T00:00:00Z' FROM h;
            INSERT INTO order_intents (intent_id,tenant_id,venue_id,account_scope,client_order_id,position_id,kind,params,venue_outcome,created_at)
                SELECT i, '{tenant}','binance:spot','{s}', c || '-' || n, p, k, '{{}}', 'success', '2026-10-02T00:00:00Z'
                FROM h, LATERAL (VALUES (e,'e','entry'),(pr,'p','protection'),(x,'x','exit')) v(i,c,k);
            INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,last_client_order_id,owner,intent_id,position_id,kind,side,order_type,orig_qty,stop_price,status,phase,executed_cum,fills_qty,last_checked_at,live_seen_at,terminal_seen_at)
                SELECT 'binance:spot','{s}','BTCUSDT',(3000000000 + n * 10 + o)::text,'{tenant}',c || '-' || n,c || '-' || n,'leg',i,p,k,side,'LIMIT',1,
                       CASE WHEN k = 'stop' THEN 90 END,st,'terminal',q,q,'2026-10-03T00:00:00Z','2026-10-02T00:00:00Z','2026-10-03T00:00:00Z'
                FROM h, LATERAL (VALUES (1,e,'e','entry','BUY','FILLED',1),(2,pr,'p','stop','SELL','CANCELED',0),(3,x,'x','sell','SELL','FILLED',0.9)) v(o,i,c,k,side,st,q);
            INSERT INTO order_intents (intent_id,tenant_id,venue_id,account_scope,client_order_id,position_id,kind,cancels_order_id,params,created_at)
                SELECT gen_random_uuid(),'{tenant}','binance:spot','{s}','c-' || n,p,'cancel',(3000000000 + n * 10 + 2)::text,'{{}}','2026-10-03T00:00:00Z'
                FROM h WHERE n <= 64;
            {change}
            DROP TABLE h;"))
        .await?;
        let pre = read_pre(&pool.connect_options(), scope, deadline()).await;
        let rows = pre.as_ref().map(|p| (p.legs.len(), p.orders.len(), p.intents.len(), p.w_pool));
        let verdict = judged(&pool, scope, w_pool).await?;
        match refused {
            None => {
                ensure!(rows == Ok((0, 0, 0, w_pool)), "{name}: {rows:?}");
                ensure!(verdict == Classification::Clean, "{name}: {verdict:?}");
            },
            Some(reason) => {
                ensure!(
                    verdict == Classification::Incomplete(reason),
                    "{name}: {verdict:?} {rows:?}"
                );
            },
        }
    }
    Ok(())
}

/// [AE] The pre statement with the pool at 8l's §7.2 cardinality in the
/// scope (200 legs, half closed and written off, 2,000 intents, 1,000 orders,
/// 10,000 fills): one statement per read, EXPLAIN (ANALYZE, BUFFERS)
/// printed, and the max of 20 runs far inside 1 s.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_pre_statement_stays_within_its_bound(pool: PgPool) -> Result<()> {
    let f = Fixture::new(&pool).await?;
    let scope = bound_to(&f, installed(&pool, &f).await?);
    let (tenant, s) = (f.tenant, &f.scope);
    replica(&pool, &format!("
        CREATE TEMP TABLE g AS SELECT n, gen_random_uuid() AS p, gen_random_uuid() AS a, n % 2 = 0 AS closed
            FROM generate_series(1,200) n;
        INSERT INTO balance_legs (position_id,tenant_id,venue_id,account_scope,symbol,admission_intent_id,decided_month,target_trigger,gross_qty,acquisition_cost,base_commission,base_commission_final,executable_qty,consumed_cum,created_at,closed_at)
            SELECT p,'{tenant}','binance:spot','{s}','BTCUSDT',a,'2026-10-01',90,1,100,0.001,true,0.9,
                   CASE WHEN closed THEN 0.9 ELSE 0 END,'2026-10-01T00:00:00Z',CASE WHEN closed THEN timestamptz '2026-10-20T00:00:00Z' END FROM g;
        INSERT INTO dust_ledger (position_id,tenant_id,venue_id,account_scope,symbol,entry_dust,write_off,pooled,close_at,last_fill_at)
            SELECT p,'{tenant}','binance:spot','{s}','BTCUSDT',0.099,0,0.099,'2026-10-20T00:00:00Z','2026-10-20T00:00:00Z' FROM g WHERE closed;
        CREATE TEMP TABLE j AS SELECT g.p, g.a, k, CASE WHEN k = 1 THEN g.a ELSE gen_random_uuid() END AS i
            FROM g, generate_series(1,10) k;
        INSERT INTO order_intents (intent_id,tenant_id,venue_id,account_scope,client_order_id,position_id,kind,params,venue_outcome,created_at)
            SELECT i,'{tenant}','binance:spot','{s}',i::text,p,CASE WHEN k=1 THEN 'entry' WHEN k<=5 THEN 'protection' ELSE 'cancel' END,
                   '{{}}','success','2026-10-02T00:00:00Z' FROM j;
        INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,last_client_order_id,owner,intent_id,position_id,kind,side,order_type,orig_qty,stop_price,status,phase,executed_cum,fills_qty,last_checked_at,live_seen_at,terminal_seen_at)
            SELECT 'binance:spot','{s}','BTCUSDT',(2000000000+row_number() OVER ())::text,'{tenant}',i::text,i::text,'leg',i,p,
                   CASE WHEN k=1 THEN 'entry' ELSE 'stop' END,CASE WHEN k=1 THEN 'BUY' ELSE 'SELL' END,'MARKET',1,
                   CASE WHEN k>1 THEN 90 END,'FILLED','terminal',1,1,'2026-10-03T00:00:00Z','2026-10-02T00:00:00Z','2026-10-03T00:00:00Z' FROM j WHERE k<=5;
        INSERT INTO order_fills SELECT 'binance:spot','{s}','BTCUSDT',(o.exchange_order_id::bigint*10+t)::text,o.exchange_order_id,
                   '{tenant}',100,0.1,10,0.0001,CASE o.side WHEN 'BUY' THEN 'BTC' ELSE 'USDT' END,'2026-10-02T00:00:00Z','2026-10-03T00:00:00Z'
            FROM venue_orders o, generate_series(1,10) t WHERE o.tenant_id='{tenant}';
        DROP TABLE j; DROP TABLE g;")).await?;
    sqlx::raw_sql("ANALYZE balance_legs, dust_ledger, venue_orders, order_fills, order_intents")
        .execute(&pool)
        .await?;
    let counts: (i64, i64, i64, i64) = sqlx::query_as("SELECT (SELECT count(*) FROM balance_legs WHERE tenant_id=$1),(SELECT count(*) FROM order_intents WHERE tenant_id=$1),(SELECT count(*) FROM venue_orders WHERE tenant_id=$1),(SELECT count(*) FROM order_fills WHERE tenant_id=$1)")
        .bind(tenant).fetch_one(&pool).await?;
    ensure!(counts == (200, 2000, 1000, 10000), "{counts:?}");
    let e = scope.expected;
    let bound = |sql: &'static str| {
        sqlx::query(sql)
            .bind(e.tenant_id)
            .bind(e.venue.as_str())
            .bind(e.account_scope)
            .bind(e.generation_id)
            .bind(e.process_epoch)
            .bind(e.source_audit_id)
            .bind(scope.uid)
            .bind(scope.operated)
    };
    let explain: &'static str = Box::leak(
        format!("EXPLAIN (ANALYZE, BUFFERS)\n{}", include_str!("btc_partition.sql"))
            .into_boxed_str(),
    );
    for row in bound(explain).fetch_all(&pool).await? {
        println!("PRE_BOUND {}", row.get::<String, _>(0));
    }
    let mut max = Duration::ZERO;
    let mut returned = 0;
    for _ in 0..20 {
        let at = std::time::Instant::now();
        returned = bound(include_str!("btc_partition.sql")).fetch_all(&pool).await?.len();
        max = max.max(at.elapsed());
    }
    let (proxy, options) = proxied(&pool).await?;
    proxy.enable_exact_query_trace(8);
    let _ = read_pre(&options, scope, deadline()).await;
    let statements = proxy.query_trace().len();
    println!(
        "PRE_BOUND max_ms={:.3} rows={returned} statements={statements}",
        max.as_secs_f64() * 1e3
    );
    ensure!(statements == 1, "{:?}", proxy.query_trace());
    ensure!(max < Duration::from_secs(1), "{max:?}");
    Ok(())
}

/// An open leg's admission is always returned, whatever its proof: an
/// admission that names a cancel intent linked to the leg's entry order is an
/// attribution contradiction, even when that cancel's target is a correctly
/// linked terminal stop (its proof is true). Leaving it out would leave the
/// leg with no admission to judge and classify Clean (8l-6d1 code review r1).
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn an_open_leg_admission_is_judged_even_when_proven(pool: PgPool) -> Result<()> {
    let f = Fixture::new(&pool).await?;
    let scope = bound_to(&f, installed(&pool, &f).await?);
    let (tenant, s) = (f.tenant, &f.scope);
    let (position, admission, protection) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    replica(&pool, &format!("
        INSERT INTO balance_legs (position_id,tenant_id,venue_id,account_scope,symbol,admission_intent_id,decided_month,target_trigger,gross_qty,acquisition_cost,base_commission,base_commission_final,executable_qty,consumed_cum,created_at)
            VALUES ('{position}','{tenant}','binance:spot','{s}','BTCUSDT','{admission}','2026-11-01',90,1,100,0.001,true,0.9,0,'2026-11-01T00:00:00Z');
        INSERT INTO order_intents (intent_id,tenant_id,venue_id,account_scope,client_order_id,position_id,kind,cancels_order_id,params,created_at)
            VALUES ('{admission}','{tenant}','binance:spot','{s}','adm-1','{position}','cancel','4000000002','{{}}','2026-11-02T00:00:00Z');
        INSERT INTO order_intents (intent_id,tenant_id,venue_id,account_scope,client_order_id,position_id,kind,params,venue_outcome,created_at)
            VALUES ('{protection}','{tenant}','binance:spot','{s}','p-1','{position}','protection','{{}}','success','2026-11-02T00:00:00Z');
        INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,last_client_order_id,owner,intent_id,position_id,kind,side,order_type,orig_qty,stop_price,status,phase,executed_cum,fills_qty,last_checked_at,live_seen_at,terminal_seen_at)
            VALUES ('binance:spot','{s}','BTCUSDT','4000000001','{tenant}','adm-1','adm-1','leg','{admission}','{position}','entry','BUY','LIMIT',1,NULL,'FILLED','terminal',1,1,'2026-11-02T00:00:00Z','2026-11-02T00:00:00Z','2026-11-02T00:00:00Z'),
                   ('binance:spot','{s}','BTCUSDT','4000000002','{tenant}','p-1','p-1','leg','{protection}','{position}','stop','SELL','STOP_LOSS_LIMIT',1,90,'CANCELED','terminal',0,0,'2026-11-02T00:00:00Z','2026-11-02T00:00:00Z','2026-11-02T00:00:00Z');"))
    .await?;
    let pre = read_pre(&pool.connect_options(), scope, deadline()).await;
    let admission_row = pre.as_ref().map(|p| {
        p.intents
            .iter()
            .any(|i| i.intent_id == admission && i.admission_of == Some(position))
    });
    ensure!(admission_row == Ok(true), "{pre:?}");
    let verdict = judged(&pool, scope, dec!(0.95)).await?;
    ensure!(
        verdict == Classification::Incomplete(IncompleteReason::AttributionContradiction),
        "{verdict:?}"
    );
    Ok(())
}

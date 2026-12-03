//! 8p-6 first reset proofs (8p PLAN-r3 §6.6). Pure: what a month owes from
//! its view, and every refusal of the guard and of `E(B)`. PostgreSQL 16:
//! the first reset lands once with both pointers and repeats as carried;
//! appended before a crash, it is applied once on restart; its append's
//! `COMMIT` answer lost, the next poll heals it; another writer's reset
//! refuses the append and is never overwritten, before the append or between
//! it and the apply; a stale or reopened revision appends nothing; a moved
//! digest or an impaired `E(B)` appends nothing and names 8p-7. Fixture rows
//! are written directly: their writers are 8m's, 8l-3's, 8p-2's and 8p-5's.
use anyhow::{ensure, Result};
use chrono::{TimeDelta, TimeZone as _};
use robson_exec::venue::{AccountKind, VenueId};
use robson_testkit::db_proxy::{DbProxy, ProxyMode};
use rust_decimal_macros::dec;
use sqlx::postgres::PgPoolOptions;

use super::*;
use crate::{balance_accounting::GenerationCell, venue_ledger_store::cash::ExpectedQuote};

pub(in crate::boundary) const SPOT: &str = VenueId::BINANCE_SPOT;
pub(in crate::boundary) const SYMBOL: &str = "BTCUSDT"; // A labelled fixture pair, never a policy restriction.
pub(in crate::boundary) const ASSETS: &[CommissionAssets<'static>] = &[CommissionAssets {
    symbol: SYMBOL,
    base: "BTC",
    quote: "USDT",
}];
pub(in crate::boundary) const JANUARY_STREAM: &str = "system:month_boundary:2027-01";

pub(in crate::boundary) fn january() -> NaiveDate {
    NaiveDate::from_ymd_opt(2027, 1, 1).unwrap()
}

pub(in crate::boundary) fn b() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).single().unwrap()
}

/// The cutover anchor's (and the certified activation's) `as_of`.
pub(in crate::boundary) fn cut() -> DateTime<Utc> {
    "2026-12-15T12:00:00Z".parse().unwrap()
}

/// Five minutes after B, with nanoseconds the database does not keep.
pub(in crate::boundary) fn now() -> DateTime<Utc> {
    b() + TimeDelta::minutes(5) + TimeDelta::nanoseconds(123_456_789)
}

/// [`now`] as the reset's stored timestamp, to the microsecond.
pub(in crate::boundary) fn stamp() -> DateTime<Utc> {
    b() + TimeDelta::minutes(5) + TimeDelta::microseconds(123_456)
}

pub(in crate::boundary) fn command() -> Uuid {
    reset_command_id(SPOT, 2027, 1)
}

pub(in crate::boundary) fn refusal(error: &Failure) -> &Refusal {
    error
        .downcast_ref::<Refusal>()
        .unwrap_or_else(|| panic!("not a refusal: {error}"))
}

// ---- pure ----

pub(in crate::boundary) const EVENT: Uuid = Uuid::from_u128(0xe0);
pub(in crate::boundary) const ANCHOR: Uuid = Uuid::from_u128(0xa0);

/// January complete at revision 1, basis 1805, no reset recorded or landed.
pub(in crate::boundary) fn owed() -> ViewRow {
    ViewRow {
        state: "complete".into(),
        revision: 1,
        reset_revision: None,
        reset_basis: None,
        published_revision: None,
        published_basis: None,
        reset_risk: None,
        month_reset_at: None,
        month_base: None,
        month_risk: None,
        events: 0,
        bound: vec![],
    }
}

/// [`owed`] with its reset recorded and stored as [`EVENT`] at [`stamp`].
pub(in crate::boundary) fn recorded() -> ViewRow {
    ViewRow {
        reset_revision: Some(1),
        reset_basis: Some(dec!(1805)),
        published_revision: Some(1),
        published_basis: Some(dec!(1805)),
        reset_risk: Some(dec!(0)),
        events: 1,
        bound: vec![(EVENT, stamp())],
        ..owed()
    }
}

/// [`recorded`] carried by `monthly_state`.
pub(in crate::boundary) fn carried() -> ViewRow {
    ViewRow {
        month_reset_at: Some(stamp()),
        month_base: Some(dec!(1805.00000000)),
        month_risk: Some(dec!(0)),
        ..recorded()
    }
}

#[test]
fn a_month_owes_the_append_the_heal_or_nothing() {
    assert_eq!(classify(None).unwrap(), Step::NotDue);
    for state in ["pending", "reopened"] {
        let row = ViewRow { state: state.into(), ..owed() };
        assert_eq!(classify(Some(&row)).unwrap(), Step::NotDue, "{state}");
    }
    assert_eq!(classify(Some(&owed())).unwrap(), Step::Append { revision: 1 });
    assert_eq!(classify(Some(&recorded())).unwrap(), Step::Heal { event_id: EVENT });
    assert_eq!(classify(Some(&carried())).unwrap(), Step::Reflected);
    // A reopened row whose reset was appended still has it applied: the
    // stored event is the log's.
    let reopened = ViewRow { state: "reopened".into(), ..recorded() };
    assert_eq!(classify(Some(&reopened)).unwrap(), Step::Heal { event_id: EVENT });
}

#[test]
fn another_writers_reset_is_never_appended_or_replayed_over() {
    let landed = ViewRow { month_reset_at: Some(b()), ..owed() };
    assert!(matches!(classify(Some(&landed)), Err(Refusal::Foreign)));
    // Recorded and ours stored, but the month carries another reset time,
    // base or carried risk.
    for foreign in [
        ViewRow { month_reset_at: Some(b()), ..carried() },
        ViewRow {
            month_base: Some(dec!(12000)),
            ..carried()
        },
        ViewRow { month_risk: Some(dec!(1)), ..carried() },
    ] {
        assert!(matches!(classify(Some(&foreign)), Err(Refusal::Foreign)), "{foreign:?}");
    }
}

#[test]
fn only_the_one_bound_event_is_replayed() {
    for (events, bound) in [(0, vec![]), (1, vec![]), (2, vec![(EVENT, stamp())])] {
        let row = ViewRow { events, bound, ..recorded() };
        assert!(matches!(classify(Some(&row)), Err(Refusal::Unbound { .. })), "{row:?}");
    }
    let two = ViewRow {
        events: 2,
        bound: vec![(EVENT, stamp()), (Uuid::from_u128(0xe1), stamp())],
        ..recorded()
    };
    assert!(matches!(classify(Some(&two)), Err(Refusal::Unbound { events: 2, bound: 2 })));
}

#[test]
fn the_reset_is_never_replayed_under_a_newer_pointer() {
    let newer = ViewRow {
        revision: 2,
        published_revision: Some(2),
        published_basis: Some(dec!(1790)),
        ..recorded()
    };
    assert!(matches!(classify(Some(&newer)), Err(Refusal::NewerPointer(1))));
    // A recalibration applied after the reset: the reset is carried.
    let recalibrated = ViewRow {
        month_reset_at: Some(stamp()),
        month_base: Some(dec!(1790)),
        month_risk: Some(dec!(0)),
        ..newer
    };
    assert_eq!(classify(Some(&recalibrated)).unwrap(), Step::Reflected);
}

pub(in crate::boundary) fn guard() -> GuardRow {
    GuardRow {
        state: "complete".into(),
        revision: 1,
        effective_basis: Some(dec!(1805)),
        reset_revision: None,
        anchor: Some((ANCHOR, cut())),
        quote_b: Some(dec!(1805)),
        downside_total: Some(dec!(12.5)),
        stored: Some((3, 1, 2)),
        observed: (3, 1, 2),
        month_reset_at: None,
        unsuspended: true,
    }
}

#[test]
fn the_guard_approves_only_revision_n_unpublished_and_unchanged() {
    let approved = qualify_guard(&[guard()], 1).unwrap();
    assert_eq!(approved, Approved {
        revision: 1,
        basis: dec!(1805),
        risk: dec!(12.5),
        anchor: (ANCHOR, cut()),
        quote_b: dec!(1805),
    });
    let negative = GuardRow {
        effective_basis: Some(dec!(-3)),
        ..guard()
    };
    assert_eq!(qualify_guard(&[negative], 1).unwrap().basis, Decimal::ZERO, "max(0, effective)");
    assert!(matches!(qualify_guard(&[], 1), Err(Refusal::NoSnapshot)));
    assert!(matches!(
        qualify_guard(&[guard()], 2),
        Err(Refusal::Stale { revision: 1, expected: 2, .. })
    ));
    for state in ["pending", "reopened"] {
        let row = GuardRow { state: state.into(), ..guard() };
        assert!(matches!(qualify_guard(&[row], 1), Err(Refusal::Stale { .. })), "{state}");
    }
    let recorded = GuardRow { reset_revision: Some(1), ..guard() };
    assert!(matches!(qualify_guard(&[recorded], 1), Err(Refusal::Recorded(1))));
    let landed = GuardRow { month_reset_at: Some(b()), ..guard() };
    assert!(matches!(qualify_guard(&[landed], 1), Err(Refusal::Foreign)));
    let missing = GuardRow { stored: None, ..guard() };
    assert!(matches!(qualify_guard(&[missing], 1), Err(Refusal::NoRevision(1))));
    for observed in [(4, 1, 2), (3, 0, 2), (3, 1, 3)] {
        let moved = GuardRow { observed, ..guard() };
        let refused = qualify_guard(&[moved], 1).unwrap_err();
        assert!(matches!(refused, Refusal::InputsChanged { revision: 1, .. }), "{observed:?}");
        assert!(refused.to_string().contains("8p-7"), "{refused}");
    }
}

pub(in crate::boundary) fn cash(
    anchor: Option<(Uuid, DateTime<Utc>)>,
    impaired: bool,
    value: Option<Decimal>,
) -> CashState {
    CashState {
        expected: ExpectedQuote { anchor, impaired, value },
        defined_now: !impaired && value.is_some(),
        expected_now: None,
        impaired_now: false,
        open_missing: false,
        missing_before_t: false,
        withdrawal_fence: false,
        effective_minimum: None,
    }
}

#[test]
fn refuses_an_inexact_base_before_appending_a_reset() {
    let mut row = guard();
    row.effective_basis = Some(dec!(1805.000000001));
    assert!(matches!(qualify_guard(&[row], 1), Err(Refusal::Inexact(1))));
}

#[test]
fn e_b_must_still_be_revision_ns_quote() {
    let approved = qualify_guard(&[guard()], 1).unwrap();
    let anchor = Some((ANCHOR, cut()));
    assert!(qualify_cash(&approved, &cash(anchor, false, Some(dec!(1805.0)))).is_ok());
    for refused in [
        cash(Some((Uuid::from_u128(0xa1), cut())), false, Some(dec!(1805))),
        cash(anchor, true, Some(dec!(1805))),
        cash(anchor, false, None),
        cash(anchor, false, Some(dec!(1804.99))),
    ] {
        let refusal = qualify_cash(&approved, &refused).unwrap_err();
        assert!(matches!(refusal, Refusal::CashChanged(1)), "{refused:?}");
        assert!(refusal.to_string().contains("8p-7"));
    }
}

#[test]
fn only_a_first_day_names_a_month() {
    assert_eq!(boundary(january()).unwrap(), b());
    let second = NaiveDate::from_ymd_opt(2027, 1, 2).unwrap();
    assert!(matches!(boundary(second), Err(Refusal::Month(_))));
}

// ---- PostgreSQL 16 ----

/// A tenant's balance venue with no generation installed: a certified
/// activation of December 2026 at basis 0, its observed cutover anchor of
/// quote 1805 at [`cut`], and January's pending snapshot.
pub(in crate::boundary) struct Rig {
    pub(in crate::boundary) accounting: BalanceAccounting,
    pub(in crate::boundary) tenant: Uuid,
    pub(in crate::boundary) sample: Uuid,
    pub(in crate::boundary) anchor: Uuid,
}

impl Rig {
    pub(in crate::boundary) async fn new(pool: &PgPool) -> Result<Self> {
        sqlx::query("SELECT create_event_log_partitions(3)").execute(pool).await?;
        let (tenant, epoch, sample) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let (cutover, anchor) = (Uuid::now_v7(), Uuid::now_v7());
        sqlx::query(
            "INSERT INTO accounting_state (tenant_id,venue_id,budget_model) \
             VALUES ($1,$2,'net_from_start_non_expanding_v1')",
        )
        .bind(tenant)
        .bind(SPOT)
        .execute(pool)
        .await?;
        sqlx::query("INSERT INTO process_epochs (epoch_id,tenant_id,binary_version) VALUES ($1,$2,'8p-6-fixture')")
            .bind(epoch).bind(tenant).execute(pool).await?;
        sqlx::query("INSERT INTO clock_samples (sample_id,tenant_id,venue_id,process_epoch,clock_domain,send_wall_seconds,send_wall_nanoseconds,send_tick_before,send_tick_after,receive_wall_seconds,receive_wall_nanoseconds,receive_tick_before,receive_tick_after,server_ms,theta2_ns,r_low_ns,r_high_ns,u2_ns,numeric_verdict,numeric_failures,algorithm_version,recorded_at) VALUES ($1,$2,'binance:spot',$3,ROW('boottime',$4::uuid,0,0)::budget_clock_domain_v38,1794614400,0,0,0,1794614400,0,0,0,0,-3589228800000000000,0,0,3589228800200000000,'invalid',1,1,now())")
            .bind(sample).bind(tenant).bind(epoch).bind(Uuid::now_v7())
            .execute(pool).await?;
        sqlx::query(include_str!("../../tests/fixtures/cutover_run.sql"))
            .bind(SPOT)
            .bind(tenant)
            .bind(cutover)
            .execute(pool)
            .await?;
        sqlx::query("INSERT INTO cash_anchors (anchor_id,tenant_id,venue_id,kind,cutover_id,quote,as_of,send_at,receive_at,u_ns,sample_id,epoch_id,interval_start,interval_end,depends_start,depends_end)
            VALUES ($1,$2,'binance:spot','cutover',$3,1805,$4,$4+interval '150 ms',$4+interval '350 ms',150000000,$5,$6,$4,$4+interval '500 ms',$4-interval '10 s',$4+interval '500 ms')")
            .bind(anchor).bind(tenant).bind(cutover).bind(cut()).bind(sample).bind(epoch)
            .execute(pool).await?;
        sqlx::query(
            "INSERT INTO activation_bases (tenant_id, venue_id, cutover_id, month, previous_basis, \
             quote_total, basis, state, created_at) \
             VALUES ($1, $2, $3, '2026-12-01', 0, 1805, 0, 'pending', $4 - INTERVAL '1 hour')",
        )
        .bind(tenant)
        .bind(SPOT)
        .bind(cutover)
        .bind(cut())
        .execute(pool)
        .await?;
        sqlx::query(
            "UPDATE activation_bases SET state = 'certified', certified_at = $2, as_of = $2 \
             WHERE cutover_id = $1",
        )
        .bind(cutover)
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
        let accounting = BalanceAccounting::for_daemon(
            AccountKind::BalanceAccount,
            tenant,
            &VenueId::new(SPOT),
            &GenerationCell::default(),
        )
        .expect("a balance account");
        Ok(Self { accounting, tenant, sample, anchor })
    }

    /// January completed at revision 1 (8p-5's writes, as fixtures): no leg,
    /// quote_B 1805 on the cutover anchor, basis 1805, the stored `digest`.
    pub(in crate::boundary) async fn complete(
        &self,
        pool: &PgPool,
        digest: (i64, i64, i64),
    ) -> Result<()> {
        sqlx::query("INSERT INTO boundary_snapshot_revisions (tenant_id,venue_id,month,revision,as_of,anchor_id,anchor_as_of,quote_b,mark_price,mark_kline_open_time,mark_kline_close_time,floor_total,downside_total,basis,carried_count,budget_model,completed_version,evidence_hash,d_fills,d_flows,d_legs,reason,reopen_seq,computed_at,computed_clock_sample_id,computed_clock_wall_delta_ms,computed_clock_mono_delta_ms,computed_clock_verdict)
            VALUES ($1,'binance:spot',$2,1,$3,$4,$5,1805,97000.5,$3-interval '60 s',$3-interval '1 ms',0,0,1805,0,'net_from_start_non_expanding_v1',1,repeat('0',64),$7,$8,$9,'initial',NULL,$3+interval '2 minutes',$6,0,0,'valid')")
            .bind(self.tenant).bind(january()).bind(b()).bind(self.anchor).bind(cut()).bind(self.sample)
            .bind(digest.0).bind(digest.1).bind(digest.2)
            .execute(pool).await?;
        sqlx::query(
            "UPDATE boundary_snapshots SET state = 'complete', revision = 1, effective_basis = 1805, \
             completed_at = $2 WHERE tenant_id = $1",
        )
        .bind(self.tenant)
        .bind(b() + TimeDelta::minutes(2))
        .execute(pool)
        .await?;
        Ok(())
    }

    pub(in crate::boundary) async fn first(
        &self,
        pool: &PgPool,
        streams: &EventStreams,
        journal: &OrderJournal,
        at: DateTime<Utc>,
    ) -> Result<Outcome, Failure> {
        first_reset(pool, &self.accounting, streams, journal, january(), at, ASSETS).await
    }

    /// January's first append alone, as a crash at
    /// `BOUNDARY_AFTER_RESET_APPEND` leaves it.
    pub(in crate::boundary) async fn append_alone(&self, pool: &PgPool) -> Result<Uuid, Failure> {
        let reset = Reset {
            month: january(),
            revision: 1,
            stream: JANUARY_STREAM,
            command: command(),
            now: now(),
            assets: ASSETS,
        };
        append(pool, &self.accounting, &reset).await
    }

    /// January's reset and publication pointers.
    pub(in crate::boundary) async fn pointers(
        &self,
        pool: &PgPool,
    ) -> Result<(Option<i32>, Option<Decimal>, Option<i32>, Option<Decimal>)> {
        Ok(sqlx::query_as(
            "SELECT reset_revision, reset_basis, published_revision, published_basis \
             FROM boundary_snapshots WHERE tenant_id = $1",
        )
        .bind(self.tenant)
        .fetch_one(pool)
        .await?)
    }

    /// The tenant's stored resets: base, carried risk, command id.
    pub(in crate::boundary) async fn events(
        &self,
        pool: &PgPool,
    ) -> Result<Vec<(Decimal, Decimal, Option<Uuid>)>> {
        Ok(sqlx::query_as(
            "SELECT (payload->>'capital_base')::numeric, \
             (payload->>'carried_positions_risk')::numeric, command_id FROM event_log \
             WHERE tenant_id = $1 AND event_type = 'month_boundary_reset' ORDER BY seq",
        )
        .bind(self.tenant)
        .fetch_all(pool)
        .await?)
    }

    pub(in crate::boundary) async fn version(&self, pool: &PgPool) -> Result<i64> {
        Ok(sqlx::query_scalar("SELECT version FROM accounting_state WHERE tenant_id = $1")
            .bind(self.tenant)
            .fetch_one(pool)
            .await?)
    }

    /// A discovered order's buy inside the cutover anchor's hull: no flow
    /// of `E` and no digest count, but late evidence that impairs `E(B)`.
    pub(in crate::boundary) async fn foreign_fill(&self, pool: &PgPool) -> Result<()> {
        let (scope, id, time) = (format!("ctx-{}", self.tenant), "9001", cut());
        sqlx::query("INSERT INTO venue_orders (venue_id,account_scope,symbol,exchange_order_id,tenant_id,client_order_id,last_client_order_id,owner,side,order_type,orig_qty,status,phase,executed_cum,fills_qty,last_checked_at,live_seen_at,terminal_seen_at)
            VALUES ('binance:spot',$1,$2,$3,$4,$3,$3,'discovered','BUY','MARKET',0.1,'FILLED','terminal',0.1,0.1,$5,$5,$5)")
            .bind(&scope).bind(SYMBOL).bind(id).bind(self.tenant).bind(time)
            .execute(pool).await?;
        sqlx::query("INSERT INTO order_fills VALUES ('binance:spot',$1,$2,$3,$3,$4,100,0.1,10,0,'BTC',$5,$5)")
            .bind(&scope).bind(SYMBOL).bind(id).bind(self.tenant).bind(time)
            .execute(pool).await?;
        Ok(())
    }
}

/// The month's row: base, carried risk, reset time.
pub(in crate::boundary) async fn month_row(
    pool: &PgPool,
) -> Result<Option<(Decimal, Decimal, Option<DateTime<Utc>>)>> {
    Ok(sqlx::query_as(
        "SELECT capital_base, carried_risk, boundary_reset_at FROM monthly_state \
         WHERE (year, month) = (2027, 1)",
    )
    .fetch_optional(pool)
    .await?)
}

/// Another writer's reset of January (R2), as the legacy handler writes one.
pub(in crate::boundary) async fn foreign_reset(pool: &PgPool) -> Result<()> {
    sqlx::query(
        "INSERT INTO monthly_state (year, month, capital_base, carried_risk, realized_loss, \
         trades_opened, month_peak_net, boundary_reset_at, created_at) \
         VALUES (2027, 1, 12000, 0, 0, 0, 0, $1, $1)",
    )
    .bind(b() + TimeDelta::seconds(30))
    .execute(pool)
    .await?;
    Ok(())
}

pub(in crate::boundary) fn ours() -> Option<(Decimal, Decimal, Option<DateTime<Utc>>)> {
    Some((dec!(1805), dec!(0), Some(stamp())))
}

pub(in crate::boundary) fn theirs() -> Option<(Decimal, Decimal, Option<DateTime<Utc>>)> {
    Some((dec!(12000), dec!(0), Some(b() + TimeDelta::seconds(30))))
}

/// The first reset over revision 1: appended with the month's command id,
/// both pointers at (1, 1805), applied at the microsecond it carries, each
/// transaction one bump. Repeated, before and after a restart, it finds the
/// month carrying it and moves nothing.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_first_reset_lands_once_and_repeats_as_carried(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = Rig::new(&pool).await?;
    rig.complete(&pool, (0, 0, 0)).await?;
    let (streams, journal) = (EventStreams::default(), OrderJournal::unpersisted());
    let outcome = rig.first(&pool, &streams, &journal, now()).await.unwrap();
    ensure!(outcome == Outcome::Appended && outcome.applied(), "{outcome:?}");
    let one = vec![(dec!(1805), dec!(0), Some(command()))];
    ensure!(rig.events(&pool).await? == one);
    let pointers = (Some(1), Some(dec!(1805)), Some(1), Some(dec!(1805)));
    ensure!(rig.pointers(&pool).await? == pointers);
    ensure!(month_row(&pool).await? == ours(), "{:?}", month_row(&pool).await?);
    ensure!(rig.version(&pool).await? == 2, "the append and the apply bump once each");

    let later = now() + TimeDelta::minutes(1);
    for streams in [streams, EventStreams::default()] {
        let again = rig.first(&pool, &streams, &journal, later).await.unwrap();
        ensure!(again == Outcome::Reflected && again.applied(), "{again:?}");
    }
    ensure!(rig.events(&pool).await? == one);
    ensure!(rig.pointers(&pool).await? == pointers);
    ensure!(month_row(&pool).await? == ours());
    ensure!(rig.version(&pool).await? == 2, "a carried reset moves nothing");
    Ok(())
}

/// A crash at `BOUNDARY_AFTER_RESET_APPEND`: the event and both pointers are
/// committed, the month is not reset. After a restart the poll replays that
/// one event, at its own timestamp, once; nothing is appended again.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_reset_appended_before_a_crash_is_applied_once_on_restart(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = Rig::new(&pool).await?;
    rig.complete(&pool, (0, 0, 0)).await?;
    rig.append_alone(&pool).await.unwrap();
    ensure!(month_row(&pool).await?.is_none());
    ensure!(rig.version(&pool).await? == 1);
    let (restarted, journal) = (EventStreams::default(), OrderJournal::unpersisted());
    let later = now() + TimeDelta::minutes(1);
    ensure!(rig.first(&pool, &restarted, &journal, later).await.unwrap() == Outcome::Healed);
    ensure!(month_row(&pool).await? == ours(), "the stored event's own timestamp");
    ensure!(rig.events(&pool).await?.len() == 1);
    ensure!(rig.version(&pool).await? == 2);
    ensure!(rig.first(&pool, &restarted, &journal, later).await.unwrap() == Outcome::Reflected);
    ensure!(rig.version(&pool).await? == 2);
    Ok(())
}

pub(in crate::boundary) async fn through_proxy(pool: &PgPool) -> Result<(DbProxy, PgPool)> {
    let options = pool.connect_options();
    let host = (options.get_host(), options.get_port());
    let upstream = tokio::net::lookup_host(host).await?.next().expect("an address");
    let proxy = DbProxy::start(upstream).await.expect("a proxy");
    let url = robson_testkit::daemon_process::database_url_through(
        &std::env::var("DATABASE_URL")?,
        proxy.addr(),
        options.get_database().expect("a test database"),
    )
    .expect("a proxied URL");
    let proxied = PgPoolOptions::new()
        .max_connections(2)
        .test_before_acquire(false)
        .connect(&url)
        .await?;
    Ok((proxy, proxied))
}

/// Holds the pointers' `COMMIT` on the server for half a second, inside the
/// append's one-second statement bound.
pub(in crate::boundary) const SLOW_COMMIT: [&str; 2] = [
    "CREATE FUNCTION slow_commit() RETURNS trigger LANGUAGE plpgsql AS \
     $$ BEGIN PERFORM pg_sleep(0.5); RETURN NULL; END $$",
    "CREATE CONSTRAINT TRIGGER slow_commit AFTER UPDATE ON boundary_snapshots \
     DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION slow_commit()",
];

/// The append's `COMMIT` sent and its answer lost (8p PLAN-r3 §7.1): the
/// client deadline ends it, its connection is retired raw and the stream is
/// not suspended. The commit landed: the next poll finds both pointers and
/// the event, appends nothing and applies that event once.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_lost_append_commit_answer_is_healed_by_the_next_poll(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = Rig::new(&pool).await?;
    rig.complete(&pool, (0, 0, 0)).await?;
    for sql in SLOW_COMMIT {
        sqlx::query(sql).execute(&pool).await?;
    }
    let (proxy, proxied) = through_proxy(&pool).await?;
    let (streams, journal) = (EventStreams::default(), OrderJournal::unpersisted());
    let (commits, closed) = (proxy.stats().commits, proxy.closed_relays());
    let lose_answers = async {
        while proxy.stats().commits == commits {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        proxy.set_mode(ProxyMode::Blackhole);
    };
    let reset = rig.first(&proxied, &streams, &journal, now());
    let both = async { tokio::join!(lose_answers, reset) };
    let both = tokio::time::timeout(std::time::Duration::from_secs(10), both).await;
    let ((), late) = both.expect("the client deadline ends the append");
    let late = late.unwrap_err().to_string();
    ensure!(late.contains("deadline has elapsed"), "{late}");
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while proxy.closed_relays() == closed {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the append's connection is closed, not returned to the pool");
    ensure!(!streams.is_suspended(JANUARY_STREAM), "no apply ran");
    proxy.set_mode(ProxyMode::Pass);

    let pointers = (Some(1), Some(dec!(1805)), Some(1), Some(dec!(1805)));
    ensure!(rig.pointers(&pool).await? == pointers, "the commit landed");
    ensure!(month_row(&pool).await?.is_none());
    let later = now() + TimeDelta::minutes(1);
    ensure!(rig.first(&pool, &streams, &journal, later).await.unwrap() == Outcome::Healed);
    ensure!(rig.events(&pool).await? == [(dec!(1805), dec!(0), Some(command()))]);
    ensure!(month_row(&pool).await? == ours());
    ensure!(rig.first(&pool, &streams, &journal, later).await.unwrap() == Outcome::Reflected);
    Ok(())
}

/// The first reset was applied, but the projector's COMMIT answer was lost.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_lost_apply_commit_answer_never_suspends_the_exact_landed_reset(
    pool: PgPool,
) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = Rig::new(&pool).await?;
    rig.complete(&pool, (0, 0, 0)).await?;
    rig.append_alone(&pool).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    for sql in SLOW_COMMIT {
        sqlx::query(&sql.replace("ON boundary_snapshots", "ON monthly_state"))
            .execute(&pool)
            .await?;
    }
    let (proxy, proxied) = through_proxy(&pool).await?;
    let (streams, journal) = (EventStreams::default(), OrderJournal::unpersisted());
    let commits = proxy.stats().commits;
    let lose_answers = async {
        while proxy.stats().commits == commits {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        proxy.set_mode(ProxyMode::Blackhole);
    };
    let reset = rig.first(&proxied, &streams, &journal, now());
    let ((), result) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(lose_answers, reset)
    })
    .await?;
    let _ = result;
    ensure!(!streams.is_suspended(JANUARY_STREAM));
    proxy.set_mode(ProxyMode::Pass);
    ensure!(month_row(&pool).await? == ours(), "COMMIT landed");
    ensure!(rig.first(&pool, &streams, &journal, now()).await.unwrap() == Outcome::Reflected);
    ensure!(rig.events(&pool).await? == [(dec!(1805), dec!(0), Some(command()))]);
    Ok(())
}

/// R2 before the append: another writer's January reset refuses the poll
/// and, in the append's own transaction, the guard; nothing is appended,
/// recorded, bumped or overwritten.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_foreign_reset_refuses_the_append(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = Rig::new(&pool).await?;
    rig.complete(&pool, (0, 0, 0)).await?;
    foreign_reset(&pool).await?;
    let (streams, journal) = (EventStreams::default(), OrderJournal::unpersisted());
    let refused = rig.first(&pool, &streams, &journal, now()).await.unwrap_err();
    ensure!(matches!(refusal(&refused), Refusal::Foreign), "{refused}");
    let guarded = rig.append_alone(&pool).await.unwrap_err();
    ensure!(matches!(refusal(&guarded), Refusal::Foreign), "{guarded}");
    ensure!(rig.events(&pool).await?.is_empty());
    ensure!(rig.pointers(&pool).await? == (None, None, None, None));
    ensure!(rig.version(&pool).await? == 0, "the refused guard rolled its bump back");
    ensure!(month_row(&pool).await? == theirs());
    ensure!(!streams.is_suspended(JANUARY_STREAM));
    Ok(())
}

/// R2 between the append and its apply: the poll does not replay over the
/// other writer's reset, and the guarded write itself, reached directly as a
/// race would reach it, writes nothing and moves no version.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_foreign_reset_after_the_append_is_never_replayed_over(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = Rig::new(&pool).await?;
    rig.complete(&pool, (0, 0, 0)).await?;
    let event_id = rig.append_alone(&pool).await.unwrap();
    foreign_reset(&pool).await?;
    let (streams, journal) = (EventStreams::default(), OrderJournal::unpersisted());
    let refused = rig.first(&pool, &streams, &journal, now()).await.unwrap_err();
    ensure!(matches!(refusal(&refused), Refusal::Foreign), "{refused}");
    let accounting = &rig.accounting;
    let raced = apply(
        &pool,
        accounting,
        &streams,
        &journal,
        january(),
        JANUARY_STREAM,
        command(),
        event_id,
    );
    let raced = raced.await.unwrap_err();
    ensure!(matches!(refusal(&raced), Refusal::Foreign), "{raced}");
    ensure!(month_row(&pool).await? == theirs());
    ensure!(rig.events(&pool).await?.len() == 1);
    ensure!(rig.version(&pool).await? == 1, "only the append bumped");
    ensure!(!streams.is_suspended(JANUARY_STREAM), "a refused write is not a failed apply");
    Ok(())
}

/// The guard holds the revision the view found: an append for another
/// revision refuses as stale, and a reopened snapshot owes nothing and
/// refuses the append for its revision. Nothing is appended or bumped.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_stale_or_reopened_revision_appends_nothing(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = Rig::new(&pool).await?;
    let (streams, journal) = (EventStreams::default(), OrderJournal::unpersisted());
    ensure!(rig.first(&pool, &streams, &journal, now()).await.unwrap() == Outcome::NotDue);
    rig.complete(&pool, (0, 0, 0)).await?;
    let stale = Reset {
        month: january(),
        revision: 2,
        stream: JANUARY_STREAM,
        command: command(),
        now: now(),
        assets: ASSETS,
    };
    let refused = append(&pool, &rig.accounting, &stale).await.unwrap_err();
    ensure!(
        matches!(refusal(&refused), Refusal::Stale { revision: 1, expected: 2, .. }),
        "{refused}"
    );
    sqlx::query(
        "UPDATE boundary_snapshots SET state = 'reopened', reopen_count = 1 WHERE tenant_id = $1",
    )
    .bind(rig.tenant)
    .execute(&pool)
    .await?;
    ensure!(rig.first(&pool, &streams, &journal, now()).await.unwrap() == Outcome::NotDue);
    let reopened = rig.append_alone(&pool).await.unwrap_err();
    ensure!(matches!(refusal(&reopened), Refusal::Stale { .. }), "{reopened}");
    ensure!(rig.events(&pool).await?.is_empty());
    ensure!(rig.version(&pool).await? == 0);
    ensure!(month_row(&pool).await?.is_none());
    Ok(())
}

/// A revision whose stored digest is no longer the observed one stays
/// unpublished, so invalid: nothing is appended, recorded or bumped, and the
/// refusal names 8p-7's missing durable reopen. No positive acceptance.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_moved_digest_appends_nothing_and_names_8p_7(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = Rig::new(&pool).await?;
    rig.complete(&pool, (1, 0, 0)).await?;
    let (streams, journal) = (EventStreams::default(), OrderJournal::unpersisted());
    let refused = rig.first(&pool, &streams, &journal, now()).await.unwrap_err();
    let expected = Refusal::InputsChanged {
        revision: 1,
        stored: (1, 0, 0),
        observed: (0, 0, 0),
    };
    ensure!(refusal(&refused).to_string() == expected.to_string(), "{refused}");
    ensure!(refused.to_string().contains("8p-7"));
    ensure!(rig.events(&pool).await?.is_empty());
    ensure!(rig.pointers(&pool).await? == (None, None, None, None));
    ensure!(rig.version(&pool).await? == 0);
    ensure!(month_row(&pool).await?.is_none());
    Ok(())
}

/// Late evidence inside the anchor's hull impairs `E(B)` with every digest
/// count unchanged: nothing is appended and the refusal names 8p-7.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn an_impaired_quote_b_appends_nothing_and_names_8p_7(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = Rig::new(&pool).await?;
    rig.complete(&pool, (0, 0, 0)).await?;
    rig.foreign_fill(&pool).await?;
    let (streams, journal) = (EventStreams::default(), OrderJournal::unpersisted());
    let refused = rig.first(&pool, &streams, &journal, now()).await.unwrap_err();
    ensure!(matches!(refusal(&refused), Refusal::CashChanged(1)), "{refused}");
    ensure!(refused.to_string().contains("8p-7"));
    ensure!(rig.events(&pool).await?.is_empty());
    ensure!(rig.pointers(&pool).await? == (None, None, None, None));
    ensure!(rig.version(&pool).await? == 0);
    Ok(())
}

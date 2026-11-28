//! 8p-5 completion-transaction proofs (8p PLAN-r3 §6.5, ZB test 4) on
//! PostgreSQL 16, through [`complete`] on its own pooled connection. A
//! certified cutover at basis 0 with no leg and no flow completes revision 1
//! at quote_B = E(B), the cutover anchor's quote, with a zero digest, the
//! bumped version and a hash of its inputs; a repeated poll writes nothing.
//! Early or invalid input (a clock before B + 60 s or not valid, a misnamed
//! month, no snapshot row, a non-positive mark, pending evidence, a gate
//! invalidation after the marks were read, an owner answer for no candidate
//! stop) leaves K pending at revision 0 and the venue's version unmoved, and
//! a valid attempt still completes after them. Fixture rows are written
//! directly: their writers are 8m's and 8p-2's.
use std::sync::Arc;

use anyhow::{ensure, Result};
use chrono::{TimeDelta, TimeZone as _};
use robson_exec::{
    gate::{IncidentReason, PendingEvidence},
    order_journal::{OrderJournal, StubJournalBackend},
    venue::{AccountKind, VenueId},
    venue_ledger::{ClockVerdict, SeenAt},
};
use rust_decimal_macros::dec;
use uuid::Uuid;

use super::*;
use crate::balance_accounting::GenerationCell;

const SPOT: &str = VenueId::BINANCE_SPOT;
const SYMBOL: &str = "BTCUSDT"; // A labelled fixture pair, never a policy restriction.
const ASSETS: &[CommissionAssets<'static>] = &[CommissionAssets {
    symbol: SYMBOL,
    base: "BTC",
    quote: "USDT",
}];

fn january() -> NaiveDate {
    NaiveDate::from_ymd_opt(2027, 1, 1).unwrap()
}

fn b() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).single().unwrap()
}

/// The cutover anchor's (and the certified activation's) `as_of`.
fn cut() -> DateTime<Utc> {
    "2026-12-15T12:00:00Z".parse().unwrap()
}

/// A December cutover certified at basis 0, its observed cutover anchor of
/// quote 1805 at [`cut`], and January's pending snapshot; the daemon's gate.
struct Rig {
    accounting: BalanceAccounting,
    gate: Arc<OperationGate>,
    tenant: Uuid,
    sample: Uuid,
    anchor: Uuid,
}

/// January's snapshot (state, revision, effective basis), its revision count
/// and the venue's version.
type State = (String, i32, Option<Decimal>, i64, i64);

impl Rig {
    async fn new(pool: &PgPool) -> Result<Self> {
        let (tenant, epoch, sample) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        sqlx::query(
            "INSERT INTO accounting_state (tenant_id,venue_id,budget_model) VALUES ($1,$2,'net_from_start_non_expanding_v1')",
        )
        .bind(tenant)
        .bind(SPOT)
        .execute(pool)
        .await?;
        sqlx::query("INSERT INTO process_epochs (epoch_id,tenant_id,binary_version) VALUES ($1,$2,'8p-5-fixture')")
            .bind(epoch).bind(tenant).execute(pool).await?;
        sqlx::query("INSERT INTO clock_samples (sample_id,tenant_id,venue_id,process_epoch,clock_domain,send_wall_seconds,send_wall_nanoseconds,send_tick_before,send_tick_after,receive_wall_seconds,receive_wall_nanoseconds,receive_tick_before,receive_tick_after,server_ms,theta2_ns,r_low_ns,r_high_ns,u2_ns,numeric_verdict,numeric_failures,algorithm_version,recorded_at) VALUES ($1,$2,'binance:spot',$3,ROW('boottime',$4::uuid,0,0)::budget_clock_domain_v38,1794614400,0,0,0,1794614400,0,0,0,0,-3589228800000000000,0,0,3589228800200000000,'invalid',1,1,now())")
            .bind(sample).bind(tenant).bind(epoch).bind(Uuid::now_v7())
            .execute(pool).await?;
        let venue = VenueId::new(SPOT);
        let accounting = BalanceAccounting::for_daemon(
            AccountKind::BalanceAccount,
            tenant,
            &venue,
            &GenerationCell::default(),
        )
        .expect("a balance account");
        let gate = OrderJournal::new(Arc::new(StubJournalBackend::default()), &venue)
            .gate()
            .clone();
        let cutover = Uuid::now_v7();
        sqlx::query(include_str!("../../tests/fixtures/cutover_run.sql"))
            .bind(SPOT)
            .bind(tenant)
            .bind(cutover)
            .execute(pool)
            .await?;
        let anchor = Uuid::now_v7();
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
        Ok(Self { accounting, gate, tenant, sample, anchor })
    }

    /// January at `now` with a valid clock, mark 97000.5, the gate's current
    /// marks and no lookup or leg evidence.
    fn attempt(&self, now: DateTime<Utc>) -> Attempt<'static> {
        Attempt {
            month: january(),
            now,
            clock: ClockEvidence {
                sample_id: self.sample,
                wall_delta_ms: 4,
                mono_delta_ms: 5,
                verdict: ClockVerdict::Valid,
            },
            mark: dec!(97000.5),
            marks: self.gate.invalidity_marks(),
            lookups: &[],
            legs: &[],
            assets: ASSETS,
        }
    }

    async fn complete(&self, pool: &PgPool, attempt: &Attempt<'_>) -> Result<Written, Refusal> {
        complete(pool, &self.accounting, &self.gate, attempt).await
    }

    async fn state(&self, pool: &PgPool) -> Result<State> {
        Ok(sqlx::query_as(
            "SELECT s.state, s.revision, s.effective_basis, \
             (SELECT count(*) FROM boundary_snapshot_revisions r WHERE r.tenant_id = $1), a.version \
             FROM boundary_snapshots s JOIN accounting_state a USING (tenant_id, venue_id) \
             WHERE s.tenant_id = $1",
        )
        .bind(self.tenant)
        .fetch_one(pool)
        .await?)
    }
}

fn minutes(n: i64) -> DateTime<Utc> {
    b() + TimeDelta::minutes(n)
}

/// ZB test 4 through the transaction: the certified cutover's basis is 0
/// and no leg or flow exists, so revision 1 completes at quote_B = E(B) =
/// 1805, the cutover anchor's quote, positive; the snapshot is complete at
/// effective 1805; the revision stores the kline's times, a zero digest, the
/// bumped version, the clock and a 64-digit hash. A repeated poll finds the
/// month complete and moves nothing.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn zero_basis_certified_cutover_completes_revision_one_at_its_quote(
    pool: PgPool,
) -> Result<()> {
    let rig = Rig::new(&pool).await?;
    let (.., before) = rig.state(&pool).await?;
    let written = rig.complete(&pool, &rig.attempt(minutes(5))).await?;
    let expected = Written {
        revision: 1,
        effective_basis: dec!(1805),
        carried: 0,
    };
    ensure!(written == expected, "{written:?}");
    let state = rig.state(&pool).await?;
    ensure!(state == ("complete".into(), 1, Some(dec!(1805)), 1, before + 1), "{state:?}");
    type Revision = (Decimal, Decimal, Decimal, Decimal, i32, String, Option<i32>, Uuid, i64);
    let revision: Revision = sqlx::query_as(
        "SELECT quote_b, basis, floor_total, downside_total, carried_count, reason, reopen_seq, \
         anchor_id, completed_version FROM boundary_snapshot_revisions WHERE tenant_id = $1",
    )
    .bind(rig.tenant)
    .fetch_one(&pool)
    .await?;
    let initial = (
        dec!(1805),
        dec!(1805),
        dec!(0),
        dec!(0),
        0,
        "initial".to_string(),
        None,
        rig.anchor,
        before + 1,
    );
    ensure!(revision == initial, "{revision:?}");
    type Mark = (Decimal, DateTime<Utc>, DateTime<Utc>, i64, i64, i64, String);
    let mark: Mark = sqlx::query_as(
        "SELECT mark_price, mark_kline_open_time, mark_kline_close_time, d_fills, d_flows, d_legs, \
         evidence_hash FROM boundary_snapshot_revisions WHERE tenant_id = $1",
    )
    .bind(rig.tenant)
    .fetch_one(&pool)
    .await?;
    let kline = (b() - TimeDelta::seconds(60), b() - TimeDelta::milliseconds(1));
    ensure!((mark.0, mark.1, mark.2) == (dec!(97000.5), kline.0, kline.1), "{mark:?}");
    ensure!((mark.3, mark.4, mark.5) == (0, 0, 0), "{mark:?}");
    let hex = mark.6.len() == 64 && mark.6.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'));
    ensure!(hex, "{}", mark.6);
    let clocked: (Uuid, i64, i64, DateTime<Utc>, DateTime<Utc>) = sqlx::query_as(
        "SELECT r.computed_clock_sample_id, r.computed_clock_wall_delta_ms, \
         r.computed_clock_mono_delta_ms, r.computed_at, s.completed_at \
         FROM boundary_snapshot_revisions r JOIN boundary_snapshots s USING (tenant_id, venue_id, month) \
         WHERE r.tenant_id = $1",
    )
    .bind(rig.tenant)
    .fetch_one(&pool)
    .await?;
    ensure!(clocked == (rig.sample, 4, 5, minutes(5), minutes(5)), "{clocked:?}");

    let again = rig.complete(&pool, &rig.attempt(minutes(6))).await;
    let owed =
        matches!(&again, Err(Refusal::Context(context::Refusal::NotOwed(s))) if s == "complete");
    ensure!(owed, "{again:?}");
    ensure!(rig.state(&pool).await? == state, "a repeated poll moves nothing, nor its bump");
    Ok(())
}

/// Each early or invalid input refuses and leaves K pending at revision 0,
/// with no revision row and the venue's version unmoved (a refusal inside
/// the transaction rolls its bump back); a valid attempt then completes.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn early_or_invalid_input_keeps_k_pending(pool: PgPool) -> Result<()> {
    let rig = Rig::new(&pool).await?;
    let pending = rig.state(&pool).await?;
    ensure!(pending.0 == "pending" && (pending.1, pending.2, pending.3) == (0, None, 0));
    let unmoved = |label: &str, state: State| -> Result<()> {
        ensure!(state == pending, "{label}: {state:?}");
        Ok(())
    };

    // Before B + 60 s, or on a clock that is not valid: no statement.
    let early = rig.complete(&pool, &rig.attempt(b() + TimeDelta::seconds(59))).await;
    ensure!(matches!(early, Err(Refusal::Clock)), "{early:?}");
    unmoved("early", rig.state(&pool).await?)?;
    let mut invalid = rig.attempt(minutes(5));
    invalid.clock.verdict = ClockVerdict::Invalid;
    let invalid = rig.complete(&pool, &invalid).await;
    ensure!(matches!(invalid, Err(Refusal::Clock)), "{invalid:?}");
    let misnamed = Attempt {
        month: NaiveDate::from_ymd_opt(2027, 1, 2).unwrap(),
        ..rig.attempt(minutes(5))
    };
    let misnamed = rig.complete(&pool, &misnamed).await;
    ensure!(matches!(misnamed, Err(Refusal::Clock)), "{misnamed:?}");
    unmoved("invalid clock", rig.state(&pool).await?)?;

    // February has no snapshot row yet.
    let february = NaiveDate::from_ymd_opt(2027, 2, 1).unwrap();
    let unowed = Attempt {
        month: february,
        now: february.and_hms_opt(0, 5, 0).unwrap().and_utc(),
        ..rig.attempt(minutes(5))
    };
    let unowed = rig.complete(&pool, &unowed).await;
    let none = matches!(unowed, Err(Refusal::Context(context::Refusal::NoSnapshot)));
    ensure!(none, "{unowed:?}");
    unmoved("no snapshot", rig.state(&pool).await?)?;

    // A non-positive mark is refused after the reads, before any write.
    let unmarked = Attempt { mark: dec!(0), ..rig.attempt(minutes(5)) };
    let unmarked = rig.complete(&pool, &unmarked).await;
    ensure!(matches!(unmarked, Err(Refusal::Mark)), "{unmarked:?}");
    unmoved("mark", rig.state(&pool).await?)?;

    // Pending evidence when the marks were read refuses before BEGIN; an
    // invalidation after they were read refuses at the final qualification.
    let mut held = rig.attempt(minutes(5));
    held.marks.pending = PendingEvidence::Pending;
    let held = rig.complete(&pool, &held).await;
    ensure!(matches!(held, Err(Refusal::Marks)), "{held:?}");
    let read = rig.attempt(minutes(5));
    let _ = rig.gate.record(IncidentReason::StreamSuspended);
    let moved = rig.complete(&pool, &read).await;
    ensure!(matches!(moved, Err(Refusal::Marks)), "{moved:?}");
    unmoved("marks", rig.state(&pool).await?)?;

    // An owner answer for a stop no candidate leg holds is never dropped.
    let request = BoundaryLookup {
        position_id: Uuid::now_v7(),
        exchange_order_id: "8100003".parse().unwrap(),
    };
    let answer = LookupAnswer {
        status: "NEW".into(),
        sent: SeenAt {
            at: minutes(4),
            clock: None,
            capture: None,
        },
    };
    let lookups = [(request, answer)];
    let stray = Attempt {
        lookups: &lookups,
        ..rig.attempt(minutes(5))
    };
    let stray = rig.complete(&pool, &stray).await;
    ensure!(matches!(stray, Err(Refusal::Lookup(r)) if r == request), "{stray:?}");
    unmoved("lookup", rig.state(&pool).await?)?;

    let written = rig.complete(&pool, &rig.attempt(minutes(7))).await?;
    ensure!(written.revision == 1 && written.effective_basis == dec!(1805), "{written:?}");
    let state = rig.state(&pool).await?;
    ensure!(state == ("complete".into(), 1, Some(dec!(1805)), 1, pending.4 + 1), "{state:?}");
    Ok(())
}

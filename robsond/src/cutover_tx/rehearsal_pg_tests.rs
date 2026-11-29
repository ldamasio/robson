//! Local end-to-end cutover core rehearsal: physical PG16, real receipt
//! owner, fake HTTP venue, base zero and no venue mutation.

use anyhow::{anyhow, ensure, Result};
use chrono::{Months, Utc};
use robson_exec::{
    gate::{EpochView, MutationRefused, ReadOnlyReason},
    order_journal::OrderJournal,
    venue::AccountKind,
};
use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;

use super::{pg_tests::Rig, tx1, tx2, Tx1Input};
use crate::{
    cutover_mode::{self, FreshUid},
    cutover_observation::{observe, Expected},
    cutover_report::tests::CLEAN,
    event_streams::EventStreams,
    process_epoch::{Epoch, EpochStart, Predecessor},
    venue_clock_owner::reads::CutoverWire,
};

#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn no_capital_cutover_core_rehearsal(pool: PgPool) -> Result<()> {
    let mut rig = Rig::new(pool).await?;
    set_rehearsal_quote(&mut rig)?;
    let tenant = rig.tenant();
    let venue = "binance:spot";
    let epochs: Vec<(Uuid, i64, Option<i16>)> = sqlx::query_as(
        "SELECT epoch_id, epoch_seq, marker_version FROM public.process_epochs
         WHERE tenant_id = $1 ORDER BY epoch_seq DESC LIMIT 2",
    )
    .bind(tenant)
    .fetch_all(&rig.pool)
    .await?;
    let [(live_id, live_seq, None), (previous_id, previous_seq, Some(2))] = epochs.as_slice()
    else {
        return Err(anyhow!("expected one running epoch with a clean v2 predecessor"));
    };
    ensure!(*live_id == rig.epoch);
    let start = EpochStart {
        epoch: Epoch { epoch_id: *live_id, epoch_seq: *live_seq },
        predecessor_epoch_id: Some(*previous_id),
        predecessor: Predecessor::Marked {
            epoch_seq: *previous_seq,
            marker_version: 2,
        },
        unclean_generation: None,
        stamped_intents: 0,
        open_incidents: Vec::new(),
    };
    sqlx::query(
        "INSERT INTO public.stream_state (stream_key, tenant_id, last_seq)
         SELECT 'system:month_boundary:' || to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM'), $1, 1",
    )
    .bind(tenant)
    .execute(&rig.pool)
    .await?;

    let initial_mode = cutover_mode::read(
        &rig.pool,
        AccountKind::BalanceAccount,
        tenant,
        venue,
        &rig.accounting.account_scope,
        rig.epoch,
    )
    .await?
    .ok_or_else(|| anyhow!("Spot mode before the certificate"))?;
    ensure!(initial_mode.gate_reason() == ReadOnlyReason::Cutover);
    let journal = OrderJournal::unpersisted();
    let gate = journal.gate();
    gate.refuse_mutations(initial_mode.gate_reason())
        .map_err(|_| anyhow!("set the closed gate before the epoch"))?;
    gate.begin_epoch(
        EpochView {
            epoch_seq: *live_seq,
            unclean_reason: None,
        },
        None,
        Vec::new(),
    );
    ensure!(gate.mutation("rehearsal") == Err(MutationRefused::ReadOnly(ReadOnlyReason::Cutover)));

    let hash = rig.approve().await?;
    let initial = tx1(&rig.pool, Tx1Input {
        accounting: &rig.accounting,
        epoch: rig.epoch,
        symbol: &rig.symbol,
        venue: &rig.venue,
        runtime: CLEAN,
        approved_hash: &hash,
        gate_generation: gate.generation(),
    })
    .await?;
    let streams = EventStreams::default();
    let ctx = tx2::Tx2Context {
        pool: &rig.pool,
        accounting: &rig.accounting,
        streams: &streams,
        journal: &journal,
    };
    let advanced = tx2::continue_run(ctx, initial.cutover_id).await?;
    ensure!(advanced.version == initial.v1 + 2);
    let run = tx2::read_pending(&rig.pool, tenant, venue)
        .await?
        .ok_or_else(|| anyhow!("cutover run is pending before its observations"))?;
    ensure!(run.basis == Decimal::ZERO);
    let expected = Expected {
        uid: &run.uid,
        quote_total: run.quote_total,
        epoch: rig.epoch,
        pair: &rig.symbol,
    };
    let wire =
        CutoverWire::start(&rig.pool, tenant, &start, expected.uid, expected.quote_total).await;

    let completed = tx2::completion::complete(
        ctx,
        tx2::completion::CompletionInput {
            epoch: rig.epoch,
            symbol: &rig.symbol,
            gate_generation: gate.generation(),
        },
        advanced,
        &wire.reads,
    )
    .await?;
    ensure!(completed.cutover_id == initial.cutover_id && completed.version == initial.v1 + 3);
    ensure!(
        tx2::completion::status(&rig.pool, tenant, venue, initial.cutover_id).await?
            == tx2::completion::RunStatus::Complete,
    );

    wire.verify_and_stop(2).await;
    let state: (String, Decimal, bool, bool, bool, i64, i64) = sqlx::query_as(
        "SELECT r.state, b.basis, b.as_of = a.as_of, k.cut = a.as_of, k.source = 'cutover',
                s.version, (SELECT count(*) FROM public.event_log WHERE command_id = r.command_id)
         FROM public.venue_cutovers r
         JOIN public.accounting_state s USING (tenant_id, venue_id)
         JOIN public.activation_bases b USING (tenant_id, venue_id, cutover_id)
         JOIN public.cash_anchors a USING (tenant_id, venue_id, cutover_id)
         JOIN public.cash_checkpoints k ON (k.tenant_id, k.venue_id, k.anchor_id) = (a.tenant_id, a.venue_id, a.anchor_id)
         WHERE r.cutover_id = $1 AND b.state = 'certified'",
    )
    .bind(initial.cutover_id)
    .fetch_one(&rig.pool)
    .await?;
    ensure!(
        state == ("complete".into(), Decimal::ZERO, true, true, true, initial.v1 + 3, 1),
        "{state:?}"
    );
    ensure!(gate.mutation("rehearsal") == Err(MutationRefused::ReadOnly(ReadOnlyReason::Cutover)));

    crate::process_epoch::mark_clean_stop(&rig.pool, start.epoch)
        .await
        .map_err(|e| anyhow!("{e}"))?;
    let restarted =
        crate::process_epoch::start_balance_epoch(&rig.pool, tenant, "rehearsal-restart").await?;
    ensure!(restarted.predecessor_epoch_id == Some(rig.epoch));
    ensure!(restarted.unclean_generation.is_none());
    let selected = cutover_mode::read(
        &rig.pool,
        AccountKind::BalanceAccount,
        tenant,
        venue,
        &rig.accounting.account_scope,
        restarted.epoch.epoch_id,
    )
    .await?
    .ok_or_else(|| anyhow!("Spot mode at the next start"))?;
    ensure!(selected.gate_reason() == ReadOnlyReason::PreActivation);
    let restarted_expected = Expected {
        epoch: restarted.epoch.epoch_id,
        ..expected
    };
    let restarted_wire = CutoverWire::start(
        &rig.pool,
        tenant,
        &restarted,
        restarted_expected.uid,
        restarted_expected.quote_total,
    )
    .await;
    let account = observe(&restarted_wire.reads, &restarted_expected)
        .await
        .map_err(|e| anyhow!("restart account qualification: {e:?}"))?;
    ensure!(account.epoch_id == restarted.epoch.epoch_id);
    let mode = selected.qualify(FreshUid::new(account.epoch_id, account.uid()))?;
    ensure!(mode.gate_reason() == ReadOnlyReason::PreActivation);
    let new_gate = OrderJournal::unpersisted();
    new_gate
        .gate()
        .refuse_mutations(mode.gate_reason())
        .map_err(|_| anyhow!("set the restarted closed gate before the epoch"))?;
    ensure!(
        new_gate.gate().mutation("rehearsal")
            == Err(MutationRefused::ReadOnly(ReadOnlyReason::PreActivation))
    );
    rehearse_first_boundary(
        &rig,
        &streams,
        &new_gate,
        restarted_wire,
        account.sample_id,
        expected.quote_total,
    )
    .await
}

/// A clean predecessor and its zero reset, before the daemon owns an epoch.
pub(crate) async fn seed_daemon_rehearsal(pool: &PgPool) -> Result<Uuid> {
    let rig = Rig::new(pool.clone()).await?;
    sqlx::query("DELETE FROM public.process_epochs WHERE epoch_id = $1")
        .bind(rig.epoch)
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO public.stream_state (stream_key, tenant_id, last_seq)
         SELECT 'system:month_boundary:' || to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM'), $1, 1",
    )
    .bind(rig.tenant())
    .execute(pool)
    .await?;
    Ok(rig.tenant())
}

/// Continue the actual daemon's certificate on its own durable database.
pub(crate) async fn rehearse_daemon_first_boundary(
    pool: &PgPool,
    tenant: Uuid,
    uid: &str,
    quote: Decimal,
) -> Result<()> {
    use robson_exec::venue::VenueId;

    use crate::{
        balance_accounting::{BalanceAccounting, GenerationCell},
        cutover_report::tests::{green, symbol},
    };

    let venue = VenueId::new(VenueId::BINANCE_SPOT);
    let restarted =
        crate::process_epoch::start_balance_epoch(pool, tenant, "8m7-runtime-resume").await?;
    ensure!(restarted.predecessor_epoch_id.is_some() && restarted.unclean_generation.is_none());
    let rig = Rig {
        pool: pool.clone(),
        accounting: BalanceAccounting::for_daemon(
            AccountKind::BalanceAccount,
            tenant,
            &venue,
            &GenerationCell::default(),
        )
        .ok_or_else(|| anyhow!("the restarted Spot accounting scope"))?,
        epoch: restarted.epoch.epoch_id,
        symbol: symbol(),
        venue: green().1,
    };
    let selected = cutover_mode::read(
        pool,
        AccountKind::BalanceAccount,
        tenant,
        venue.as_str(),
        &rig.accounting.account_scope,
        rig.epoch,
    )
    .await?
    .ok_or_else(|| anyhow!("pre-activation mode of the restarted certificate"))?;
    let wire = CutoverWire::start(pool, tenant, &restarted, uid, quote).await;
    let observed = observe(&wire.reads, &Expected {
        uid,
        quote_total: quote,
        epoch: rig.epoch,
        pair: &rig.symbol,
    })
    .await
    .map_err(|e| anyhow!("ordinary ACCOUNT qualification: {e:?}"))?;
    let mode = selected.qualify(FreshUid::new(observed.epoch_id, observed.uid()))?;
    ensure!(mode.gate_reason() == ReadOnlyReason::PreActivation);
    let journal = OrderJournal::unpersisted();
    journal
        .gate()
        .refuse_mutations(mode.gate_reason())
        .map_err(|_| anyhow!("set read-only before the restarted epoch"))?;
    journal.gate().begin_epoch(
        EpochView {
            epoch_seq: restarted.epoch.epoch_seq,
            unclean_reason: None,
        },
        None,
        Vec::new(),
    );
    rehearse_first_boundary(
        &rig,
        &EventStreams::default(),
        &journal,
        wire,
        observed.sample_id,
        quote,
    )
    .await
}

/// The simulated quote is exactly representable in monthly_state (scale 8).
pub(super) fn set_rehearsal_quote(rig: &mut Rig) -> Result<()> {
    let account = rig.venue.account.as_mut().map_err(|e| anyhow!("{e}"))?;
    let (_, held) = account
        .holdings
        .iter_mut()
        .find(|(asset, _)| asset == rig.symbol.quote())
        .ok_or_else(|| anyhow!("the rehearsal account has its quote asset"))?;
    held.free = Decimal::from(1805);
    held.locked = Decimal::ZERO;
    Ok(())
}

/// The certificate's real anchor, followed across a fixture month boundary.
pub(super) async fn rehearse_first_boundary(
    rig: &Rig,
    streams: &EventStreams,
    journal: &OrderJournal,
    wire: CutoverWire,
    sample: Uuid,
    expected_quote: Decimal,
) -> Result<()> {
    use chrono::{Datelike as _, TimeDelta};
    use robson_exec::{
        boundary_carry::RobsonTime,
        venue_ledger::{ClockEvidence, ClockVerdict},
    };

    use crate::{
        boundary::{self, completion, first_reset, mark, validity},
        venue_ledger_store::settlement::CommissionAssets,
    };

    let venue = rig.accounting.venue.as_str();
    let tenant = rig.tenant();
    let cutover_month: chrono::NaiveDate = sqlx::query_scalar(
        "SELECT month FROM public.activation_bases WHERE (tenant_id, venue_id, state) = ($1, $2, 'certified')",
    )
    .bind(tenant)
    .bind(venue)
    .fetch_one(&rig.pool)
    .await?;
    let assets = [CommissionAssets {
        symbol: "BTCUSDT",
        base: "BTC",
        quote: "USDT",
    }];
    let cutover =
        validity::read(&rig.pool, &rig.accounting, streams, cutover_month, Utc::now(), &assets)
            .await
            .map_err(|e| anyhow!("{e}"))?;
    ensure!(
        cutover.invalid == Some(validity::Invalid::Basis)
            && cutover.effective_basis == Some(Decimal::ZERO),
        "{cutover:?}"
    );

    // The certificate uses the real PG/venue clocks. Only the later poll's
    // month and time are advanced by this fixture, so the rehearsal can
    // cross B without waiting on the calendar.
    let month = cutover_month.checked_add_months(Months::new(1)).unwrap();
    let b = month.and_hms_opt(0, 0, 0).unwrap().and_utc();
    let now = b + TimeDelta::seconds(61);
    ensure!(
        boundary::write_pending(&rig.pool, &rig.accounting, now)
            .await
            .map_err(|e| anyhow!("{e}"))?
            == 1
    );
    let pending = validity::read(&rig.pool, &rig.accounting, streams, month, now, &assets)
        .await
        .map_err(|e| anyhow!("{e}"))?;
    ensure!(pending.invalid == Some(validity::Invalid::BoundaryPending), "{pending:?}");

    let start_ms = b.timestamp_millis() - 60_000;
    wire.script_boundary_mark(start_ms, "97000.5");
    let mark = mark::kline_at(&wire.reads, month, RobsonTime {
        at: now,
        verdict: Some(ClockVerdict::Valid),
    })
    .await
    .map_err(|e| anyhow!("{e}"))?;
    let written =
        completion::complete(&rig.pool, &rig.accounting, journal.gate(), &completion::Attempt {
            month,
            now,
            clock: ClockEvidence {
                sample_id: sample,
                wall_delta_ms: 0,
                mono_delta_ms: 0,
                verdict: ClockVerdict::Valid,
            },
            mark,
            marks: journal.gate().invalidity_marks(),
            lookups: &[],
            legs: &[],
            assets: &assets,
        })
        .await?;
    ensure!(
        written.revision == 1 && written.effective_basis == expected_quote && written.carried == 0
    );
    let pre_reset = validity::read(&rig.pool, &rig.accounting, streams, month, now, &assets)
        .await
        .map_err(|e| anyhow!("{e}"))?;
    ensure!(pre_reset.invalid == Some(validity::Invalid::MissingReset), "{pre_reset:?}");

    let reset =
        first_reset::first_reset(&rig.pool, &rig.accounting, streams, journal, month, now, &assets)
            .await
            .map_err(|e| anyhow!("{e}"))?;
    ensure!(reset == first_reset::Outcome::Appended, "{reset:?}");
    let repeated =
        first_reset::first_reset(&rig.pool, &rig.accounting, streams, journal, month, now, &assets)
            .await
            .map_err(|e| anyhow!("{e}"))?;
    ensure!(repeated == first_reset::Outcome::Reflected, "{repeated:?}");

    let tokens: (i32, Decimal, i32, Decimal, i64) = sqlx::query_as(
        "SELECT s.reset_revision, s.reset_basis, s.published_revision, s.published_basis,
            (SELECT count(*) FROM public.event_log e WHERE (e.tenant_id, e.command_id) = ($1, $4))
         FROM public.boundary_snapshots s
         WHERE (s.tenant_id, s.venue_id, s.month) = ($1, $2, $3)",
    )
    .bind(tenant)
    .bind(venue)
    .bind(month)
    .bind(boundary::reset_command_id(venue, month.year(), month.month()))
    .fetch_one(&rig.pool)
    .await?;
    ensure!(tokens == (1, expected_quote, 1, expected_quote, 1), "{tokens:?}");
    let valid = validity::read(&rig.pool, &rig.accounting, streams, month, now, &assets)
        .await
        .map_err(|e| anyhow!("{e}"))?;
    ensure!(
        valid.invalid.is_none()
            && valid.effective_basis == Some(expected_quote)
            && valid.halt_basis == Some(expected_quote),
        "{valid:?}"
    );
    ensure!(
        journal.gate().mutation("rehearsal")
            == Err(MutationRefused::ReadOnly(ReadOnlyReason::PreActivation))
    );
    wire.verify_boundary_and_stop(start_ms).await;
    Ok(())
}

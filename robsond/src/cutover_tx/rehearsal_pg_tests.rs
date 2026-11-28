//! Local end-to-end cutover core rehearsal: physical PG16, real receipt
//! owner, fake HTTP venue, base zero and no venue mutation.

use anyhow::{anyhow, ensure, Result};
use chrono::{DateTime, Months, Utc};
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
    venue_ledger_store::cash::{read_cash_state, CashQuery},
};

#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn no_capital_cutover_core_rehearsal(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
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
    restarted_wire.verify_and_stop(1).await;

    let now = Utc::now();
    ensure!(
        crate::boundary::write_pending(&rig.pool, &rig.accounting, now)
            .await
            .map_err(|e| anyhow!("{e}"))?
            == 0
    );
    let after_boundary =
        now.checked_add_months(Months::new(1)).ok_or_else(|| anyhow!("next month"))?;
    ensure!(
        crate::boundary::write_pending(&rig.pool, &rig.accounting, after_boundary)
            .await
            .map_err(|e| anyhow!("{e}"))?
            == 1
    );
    let (state, revision, cut): (String, i32, DateTime<Utc>) = sqlx::query_as(
        "SELECT state, revision, as_of FROM public.boundary_snapshots WHERE tenant_id = $1 AND venue_id = $2",
    )
    .bind(tenant)
    .bind(venue)
    .fetch_one(&rig.pool)
    .await?;
    ensure!((state.as_str(), revision) == ("pending", 0), "{state:?}, {revision}");
    // At the first following boundary, E(B) reads the certified anchor's
    // quote using the real cash reader. The boundary is still pending:
    // no snapshot completion, reset, engine update or admission is performed.
    let mut connection = rig.pool.acquire().await?;
    let cash = read_cash_state(&mut connection, &CashQuery {
        tenant_id: tenant,
        venue: &rig.accounting.venue,
        t: cut,
        now: after_boundary,
        assets: &[],
    })
    .await?;
    ensure!(
        cash.expected.value == Some(run.quote_total) && !cash.expected.impaired,
        "{cash:?}"
    );
    ensure!(!cash.missing_before_t);
    Ok(())
}

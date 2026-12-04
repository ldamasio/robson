//! ADR-0056 step 8l-8b1 (DESIGN-r6 §4.1, §4.2): on a balance account the
//! admission's risk context and MonthlyHalt read the balance snapshot
//! (8l-8a2), never the position-account budget readers. Admission uses the
//! effective basis; the withdrawal fence and the correction closure refuse
//! it before the RiskGate; automatic MonthlyHalt uses the halt basis, is
//! confirmed by a final snapshot of the same month exhausted by its own
//! figures, and latches only while the breaker's clock is still in that
//! month. A failed or invalid snapshot never reads as a budget: admission
//! gets no capital and MonthlyHalt is not evaluated.
use chrono::{DateTime, NaiveDate, Utc};
use robson_domain::{MonthlyBudgetModel, Symbol};
use robson_engine::{PositionSummary, RiskContext};
use robson_exec::balance_valuation::ExactSum;
use rust_decimal::Decimal;
use tracing::{error, warn, Instrument};

use super::{BalanceAdmission, LatchOutcome, PositionManager};
use crate::{
    balance_accounting::BalanceAccounting,
    balance_snapshot::BalanceSnapshot,
    error::{DaemonError, DaemonResult},
};

/// A mark older than this is no mark (DESIGN-r6 D4).
const MARK_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(60);

/// The venue's operated symbols, every one its ledger has a leg of (open or
/// closed): their commission assets come from the symbol itself, never from
/// whether a tick arrived. One read-only statement before the snapshot.
const LEG_SYMBOLS: &str =
    "SELECT DISTINCT symbol FROM public.balance_legs WHERE (tenant_id, venue_id) = ($1, $2) ORDER BY symbol";

/// The latest `technical_stop_analyzed` payload of each position stream
/// asked for, in one statement (8l-8b2's `/status`; `query_events`' order).
const TECH_STOP_AUDITS: &str =
    "SELECT DISTINCT ON (stream_key) stream_key, payload::text FROM public.event_log \
     WHERE tenant_id = $1 AND event_type = 'technical_stop_analyzed' AND stream_key = ANY($2) \
     ORDER BY stream_key, occurred_at DESC, seq DESC";

/// The venue's certified activation month (8l-8c2's month view).
const CERTIFIED_MONTH: &str = "SELECT month FROM public.activation_bases \
     WHERE (tenant_id, venue_id, state) = ($1, $2, 'certified')";

/// Why a balance MonthlyHalt did not latch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HaltNotConfirmed {
    /// The final snapshot failed or is invalid.
    Invalid(String),
    /// The final snapshot is of another month than the decision's.
    OtherMonth,
    /// The final snapshot is not exhausted on its own figures.
    NotExhausted,
}

/// The recorded classification of a MonthlyDrawdown denial that a final
/// snapshot did not confirm, from the decision's snapshot (S₁):
/// `budget_closed_by_correction` when S₁'s halt basis still had budget and
/// its effective basis was corrected below it (the denial was the corrected
/// budget's); `halt_not_confirmed` otherwise (S₂ invalid, of another month,
/// or risk released after a genuine exhaustion).
pub(crate) fn classify_unconfirmed(
    admission: &BalanceAdmission,
    why: &HaltNotConfirmed,
) -> &'static str {
    match why {
        HaltNotConfirmed::NotExhausted if admission.corrected && !admission.halt_exhausted => {
            "budget_closed_by_correction"
        },
        _ => "halt_not_confirmed",
    }
}

/// A final snapshot's confirmation of a balance MonthlyHalt: its evidence,
/// recorded on the halt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HaltConfirmation {
    pub(crate) month: NaiveDate,
    pub(crate) version: i64,
    pub(crate) halt_basis: Decimal,
    pub(crate) consumed: Decimal,
    pub(crate) reserved: Decimal,
    pub(crate) remaining: Decimal,
}

impl HaltConfirmation {
    pub(crate) fn evidence(&self) -> String {
        format!(
            "confirmed by the final snapshot of {} at version {}: halt basis {}, consumed {}, \
             reserved {}, remaining {:.2} <= 0",
            self.month, self.version, self.halt_basis, self.consumed, self.reserved, self.remaining
        )
    }
}

/// The halt basis's figures: `(consumed, R_halt, remaining)` with
/// `remaining = halt_basis × budget% − consumed − R_halt` and `R_halt` the
/// legs' latents summed exactly and rounded up once (pending approvals are no
/// latent risk of open legs).
pub(crate) fn halt_figures(
    budget: impl Fn(Decimal) -> Decimal,
    snapshot: &BalanceSnapshot,
) -> Option<(Decimal, Decimal, Decimal)> {
    let halt_basis = snapshot.halt_basis?;
    let loss = -snapshot.realized_net?;
    let consumed = if loss > Decimal::ZERO {
        loss
    } else {
        Decimal::ZERO
    };
    let mut latents = ExactSum::new();
    for leg in &snapshot.legs {
        latents.add(leg.latent?);
    }
    let reserved = latents.round_up()?;
    Some((consumed, reserved, budget(halt_basis) - consumed - reserved))
}

/// `/status`'s budget figures on a balance account (8l-8b2); every figure is
/// zero when `valid` is false.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BalanceStatusFigures {
    pub(crate) valid: bool,
    pub(crate) reasons: Vec<String>,
    pub(crate) effective_basis: Decimal,
    pub(crate) halt_basis: Option<Decimal>,
    pub(crate) realized_net: Decimal,
    pub(crate) unrealized: Decimal,
    pub(crate) consumed: Decimal,
    pub(crate) reserved: Decimal,
    pub(crate) budget: Decimal,
    pub(crate) remaining: Decimal,
    pub(crate) new_slots: u32,
    pub(crate) withdrawal_fence: bool,
    pub(crate) correction_closed: bool,
    pub(crate) expected_now: Option<Decimal>,
}

impl BalanceStatusFigures {
    fn invalid(reasons: Vec<String>) -> Self {
        Self {
            valid: false,
            reasons,
            effective_basis: Decimal::ZERO,
            halt_basis: None,
            realized_net: Decimal::ZERO,
            unrealized: Decimal::ZERO,
            consumed: Decimal::ZERO,
            reserved: Decimal::ZERO,
            budget: Decimal::ZERO,
            remaining: Decimal::ZERO,
            new_slots: 0,
            withdrawal_fence: false,
            correction_closed: false,
            expected_now: None,
        }
    }

    /// Invalid figures that still carry what `snapshot` itself knows (the
    /// fence, the correction closure, the halt basis, `E(now)`): only the
    /// budget figures are unknown.
    fn invalid_on(
        snapshot: &crate::balance_snapshot::BalanceSnapshot,
        reasons: Vec<String>,
    ) -> Self {
        Self {
            withdrawal_fence: snapshot.withdrawal_fence,
            correction_closed: snapshot.correction_closed,
            halt_basis: snapshot.halt_basis,
            expected_now: snapshot.expected_now,
            ..Self::invalid(reasons)
        }
    }
}

/// A pending approval's reservation term, kept exact until the aggregate's
/// one rounding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingTerm {
    /// Its cost-priced planned risk.
    Planned(Decimal),
    /// Its stop distance (≥ 0) times its quantity.
    Distance {
        distance: Decimal,
        quantity: Decimal,
    },
}

impl PendingTerm {
    pub(crate) fn add_to(self, sum: &mut ExactSum) {
        match self {
            Self::Planned(risk) => sum.add(risk),
            Self::Distance { distance, quantity } => sum.add_product(distance, quantity),
        }
    }
}

/// A point of a balance MonthlyHalt where a test pauses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HaltPoint {
    /// The automatic evaluation, after S₁ and before S₂.
    BetweenSnapshots,
    /// Either consumer, after S₂ confirmed and before the breaker's lock.
    BeforeLatch,
}

#[cfg(test)]
pub(crate) type HaltSeam =
    tokio::sync::mpsc::UnboundedSender<(HaltPoint, tokio::sync::oneshot::Sender<()>)>;

impl<E: robson_exec::ExchangePort + 'static, S: robson_store::Store + 'static>
    PositionManager<E, S>
{
    /// The balance budget's clock: the wall clock, or a test's.
    pub(crate) fn balance_now(&self) -> DateTime<Utc> {
        #[cfg(test)]
        if let Some(at) = *self.balance_clock.lock().unwrap_or_else(|e| e.into_inner()) {
            return at;
        }
        crate::wall::now()
    }

    #[cfg(test)]
    pub(crate) fn set_balance_clock(&self, at: Option<DateTime<Utc>>) {
        *self.balance_clock.lock().unwrap_or_else(|e| e.into_inner()) = at;
    }

    #[cfg(test)]
    pub(crate) fn set_halt_seam(&self, seam: Option<HaltSeam>) {
        *self.balance_halt_seam.lock().unwrap_or_else(|e| e.into_inner()) = seam;
    }

    /// A test's pause at `point` (tests only).
    async fn halt_seam(&self, point: HaltPoint) {
        #[cfg(test)]
        {
            let seam = self.balance_halt_seam.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(seam) = seam {
                let (resume, resumed) = tokio::sync::oneshot::channel();
                if seam.send((point, resume)).is_ok() {
                    let _ = resumed.await;
                }
            }
        }
        #[cfg(not(test))]
        let _ = point;
    }

    /// The operated symbols' fresh marks and their commission assets. Assets
    /// cover every symbol the venue's ledger has a leg of, every symbol with
    /// a cached tick and `also`; a mark is a validated tick no older than
    /// [`MARK_MAX_AGE`]. A held leg with no fresh mark makes the valuation
    /// refuse (fail closed); its assets never depend on a tick.
    async fn snapshot_market(
        &self,
        pool: &sqlx::PgPool,
        accounting: &BalanceAccounting,
        also: Option<&Symbol>,
    ) -> Result<(Vec<(String, Decimal)>, Vec<(String, String, String)>), String> {
        let mut assets: Vec<(String, String, String)> = Vec::new();
        let mut add_assets = |symbol: &Symbol| {
            let pair = symbol.as_pair();
            if !assets.iter().any(|(known, _, _)| *known == pair) {
                assets.push((pair, symbol.base().to_string(), symbol.quote().to_string()));
            }
        };
        // Under the snapshot's client deadline, on a connection retired
        // unless it answered: a stalled lookup never holds admission or the
        // halt evaluation past it.
        let lookup = async {
            let mut held = crate::ledger_connection::LedgerConnection::new(pool.acquire().await?);
            let traded: Vec<String> = sqlx::query_scalar(LEG_SYMBOLS)
                .bind(accounting.tenant_id)
                .bind(accounting.venue.as_str())
                .fetch_all(held.connection())
                .instrument(crate::boundary::io(1))
                .await?;
            held.finished = true;
            Ok::<_, sqlx::Error>(traded)
        };
        let traded = tokio::time::timeout(crate::balance_snapshot::CLIENT_DEADLINE, lookup)
            .await
            .map_err(|_| "the ledger's symbols passed the client deadline".to_string())?
            .map_err(|e| format!("the ledger's symbols: {e}"))?;
        for pair in &traded {
            match Symbol::from_pair(pair) {
                Ok(symbol) => add_assets(&symbol),
                Err(error) => {
                    warn!(%pair, ?error, "a leg's symbol has no assets: its fills read as unexpected")
                },
            }
        }
        let mut marks = Vec::new();
        for (key, (price, seen)) in self.last_market_price.read().await.iter() {
            if key.venue != self.venue {
                continue;
            }
            add_assets(&key.symbol);
            if seen.elapsed() <= MARK_MAX_AGE {
                marks.push((key.symbol.as_pair(), price.as_decimal()));
            }
        }
        if let Some(symbol) = also {
            add_assets(symbol);
        }
        Ok((marks, assets))
    }

    /// One balance snapshot of `now`'s month through this manager's pool,
    /// streams and journal. `Err` is no answer.
    pub(crate) async fn read_balance_snapshot(
        &self,
        accounting: &BalanceAccounting,
        now: DateTime<Utc>,
        also: Option<&Symbol>,
    ) -> Result<BalanceSnapshot, String> {
        let snapshot = self.read_snapshot_unsynced(accounting, now, also).await?;
        // Every snapshot syncs the engine's capital (8l-8c1, DESIGN-r6 §4.4).
        self.sync_from_snapshot(&snapshot);
        Ok(snapshot)
    }

    /// One balance snapshot, the engine's capital untouched: the ledger's
    /// leg symbols and the snapshot's statements under ONE client deadline,
    /// so a caller (the manager's lock holder) waits at most that long; a
    /// connection still open at the deadline is retired.
    pub(crate) async fn read_snapshot_unsynced(
        &self,
        accounting: &BalanceAccounting,
        now: DateTime<Utc>,
        also: Option<&Symbol>,
    ) -> Result<BalanceSnapshot, String> {
        tokio::time::timeout(
            crate::balance_snapshot::CLIENT_DEADLINE,
            self.read_snapshot_within(accounting, now, also),
        )
        .await
        .map_err(|_| "the balance snapshot passed its client deadline".to_string())?
    }

    async fn read_snapshot_within(
        &self,
        accounting: &BalanceAccounting,
        now: DateTime<Utc>,
        also: Option<&Symbol>,
    ) -> Result<BalanceSnapshot, String> {
        use crate::{balance_snapshot, venue_ledger_store::settlement::CommissionAssets};
        let pool = self.event_log_pool.as_ref().ok_or("no ledger pool")?;
        let (marks, assets) = self.snapshot_market(pool, accounting, also).await?;
        #[cfg(test)]
        self.after_snapshot_symbols().await;
        let marks: Vec<(&str, Decimal)> = marks.iter().map(|(s, p)| (s.as_str(), *p)).collect();
        let assets: Vec<CommissionAssets<'_>> = assets
            .iter()
            .map(|(symbol, base, quote)| CommissionAssets { symbol, base, quote })
            .collect();
        let journal = self.executor.order_journal();
        balance_snapshot::read(
            pool,
            accounting,
            &self.event_streams,
            &journal,
            &balance_snapshot::SnapshotInputs {
                now,
                assets: &assets,
                marks: &marks,
                clock: &|| self.balance_now(),
                #[cfg(test)]
                seam: None,
            },
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// The admission's risk context on a balance account (DESIGN-r6 §4.1).
    /// A failed or invalid snapshot gives no capital (the gate denies as an
    /// invalid basis, never as an exhausted budget); the withdrawal fence
    /// and the correction closure refuse before the gate; a pending
    /// approval without a stop refuses.
    pub(crate) async fn balance_risk_context(
        &self,
        accounting: &BalanceAccounting,
    ) -> DaemonResult<(RiskContext, Option<BalanceAdmission>)> {
        let no_capital = || {
            RiskContext::new(Decimal::ZERO)
                .with_budget_model(MonthlyBudgetModel::NetFromStartNonExpandingV1)
        };
        let snapshot = match self.read_balance_snapshot(accounting, self.balance_now(), None).await
        {
            Ok(snapshot) => snapshot,
            Err(failure) => {
                warn!(%failure, "balance snapshot unanswered: admission gets no capital");
                return Ok((no_capital(), None));
            },
        };
        if !snapshot.valid() {
            warn!(reasons = ?snapshot.invalid, "balance snapshot invalid: admission gets no capital");
            return Ok((no_capital(), None));
        }
        if snapshot.withdrawal_fence {
            return Err(DaemonError::AdmissionsClosed {
                reason:
                    "withdrawal_fence: an attested withdrawal this month fences admissions until \
                         the next boundary"
                        .to_string(),
            });
        }
        if snapshot.correction_closed {
            return Err(DaemonError::AdmissionsClosed {
                reason:
                    "budget_closed_by_correction: the corrected basis's budget is spent for the \
                         rest of the month"
                        .to_string(),
            });
        }
        let (Some(basis), Some(realized), Some(unrealized)) =
            (snapshot.effective_basis, snapshot.realized_net, snapshot.unrealized)
        else {
            return Ok((no_capital(), None));
        };
        let mut summaries = Vec::new();
        let mut reservation = ExactSum::new();
        for leg in snapshot.legs.iter().filter(|leg| !leg.holds_nothing) {
            let latent = leg.latent.ok_or_else(|| {
                DaemonError::Config(format!(
                    "leg {} has no latent in a valid snapshot",
                    leg.position_id
                ))
            })?;
            reservation.add(latent);
            summaries.push(PositionSummary {
                position_id: leg.position_id,
                symbol: leg.symbol.clone(),
                side: "long".to_string(),
                notional_value: leg.marked,
                initial_margin: leg.marked,
                unrealized_pnl: leg.unrealized,
                // An in-flight leg has acquired nothing yet: no entry price.
                entry_price: leg.entry_price.unwrap_or(Decimal::ZERO),
                quantity: leg.governed,
                current_stop: leg.stop_price,
                cost_priced_latent_risk: Some(latent),
            });
        }
        for record in self.pending_approvals.read().await.values() {
            let (summary, term) =
                Self::balance_pending_reservation(&record.position, &record.proposed)
                    .map_err(|reason| DaemonError::AdmissionsClosed { reason })?;
            term.add_to(&mut reservation);
            summaries.push(summary);
        }
        let reservation = reservation.round_up().ok_or_else(|| {
            DaemonError::Config("the reservation is not representable".to_string())
        })?;
        let context = RiskContext::with_month_equity(
            basis,
            summaries,
            realized,
            unrealized,
            Decimal::ZERO,
            realized + unrealized,
            Decimal::ZERO,
        )
        .with_budget_model(MonthlyBudgetModel::NetFromStartNonExpandingV1)
        .with_reservation_override(reservation);
        let policy = &self.trading_policy;
        let halt_exhausted = halt_figures(|basis| policy.monthly_budget(basis), &snapshot)
            .is_some_and(|(_, _, remaining)| remaining <= Decimal::ZERO);
        let corrected = snapshot.halt_basis.is_some_and(|halt| basis < halt);
        Ok((
            context,
            Some(BalanceAdmission {
                producer: super::admission_snapshot::AdmissionSnapshot::of(&snapshot),
                month: snapshot.month,
                version: snapshot.version,
                generation: snapshot.generation,
                halt_exhausted,
                corrected,
            }),
        ))
    }

    /// `/status`'s budget figures on a balance account (ADR-0056 step 8l-8b2,
    /// DESIGN-r6 §4.2): from one balance snapshot only. A failed or invalid
    /// snapshot, or a pending approval without a stop (its reservation
    /// unknown), shows every budget figure zero, no slots and the basis
    /// invalid, with the reasons.
    pub(crate) async fn balance_status_figures(
        &self,
        accounting: &BalanceAccounting,
    ) -> BalanceStatusFigures {
        self.balance_status_figures_at(accounting, self.balance_now()).await
    }

    /// `balance_status_figures` for the month of `now`: a snapshot read for
    /// that month, so a clock already in the next month makes it invalid
    /// (`MonthChanged`) instead of answering for another month (8l-8c2's
    /// month view checks its month first, then reads at that instant).
    pub(crate) async fn balance_status_figures_at(
        &self,
        accounting: &BalanceAccounting,
        now: DateTime<Utc>,
    ) -> BalanceStatusFigures {
        let snapshot = match self.read_balance_snapshot(accounting, now, None).await {
            Ok(snapshot) => snapshot,
            Err(failure) => {
                return BalanceStatusFigures::invalid(vec![format!("unanswered: {failure}")])
            },
        };
        if !snapshot.valid() {
            return BalanceStatusFigures::invalid_on(
                &snapshot,
                snapshot.invalid.iter().map(|reason| format!("{reason:?}")).collect(),
            );
        }
        let (Some(basis), Some(realized), Some(unrealized)) =
            (snapshot.effective_basis, snapshot.realized_net, snapshot.unrealized)
        else {
            return BalanceStatusFigures::invalid_on(&snapshot, vec!["no figures".to_string()]);
        };
        let mut reservation = ExactSum::new();
        for leg in snapshot.legs.iter().filter(|leg| !leg.holds_nothing) {
            match leg.latent {
                Some(latent) => reservation.add(latent),
                None => {
                    return BalanceStatusFigures::invalid_on(&snapshot, vec![
                        "a leg without latent".to_string(),
                    ])
                },
            }
        }
        for record in self.pending_approvals.read().await.values() {
            match Self::balance_pending_reservation(&record.position, &record.proposed) {
                Ok((_, term)) => term.add_to(&mut reservation),
                Err(reason) => return BalanceStatusFigures::invalid_on(&snapshot, vec![reason]),
            }
        }
        let Some(reserved) = reservation.round_up() else {
            return BalanceStatusFigures::invalid_on(&snapshot, vec![
                "the reservation is not representable".to_string(),
            ]);
        };
        let loss = -realized;
        let consumed = if loss > Decimal::ZERO {
            loss
        } else {
            Decimal::ZERO
        };
        let budget = self.trading_policy.monthly_budget(basis);
        let closed = snapshot.withdrawal_fence || snapshot.correction_closed;
        BalanceStatusFigures {
            valid: true,
            reasons: Vec::new(),
            effective_basis: basis,
            halt_basis: snapshot.halt_basis,
            realized_net: realized,
            unrealized,
            consumed,
            reserved,
            budget,
            remaining: budget - consumed - reserved,
            new_slots: if closed {
                0
            } else {
                self.trading_policy.slots_available(basis, consumed, reserved)
            },
            withdrawal_fence: snapshot.withdrawal_fence,
            correction_closed: snapshot.correction_closed,
            expected_now: snapshot.expected_now,
        }
    }

    /// The venue's certified activation month, `None` when it has none
    /// (8l-8c2, DESIGN-r6 §4.5): one statement under the snapshot's client
    /// deadline, on a connection retired unless it answered.
    pub(crate) async fn certified_activation_month(
        &self,
        accounting: &BalanceAccounting,
    ) -> Result<Option<NaiveDate>, String> {
        let pool = self.event_log_pool.as_ref().ok_or("no ledger pool")?;
        let lookup = async {
            let mut held = crate::ledger_connection::LedgerConnection::new(pool.acquire().await?);
            let month: Option<NaiveDate> = sqlx::query_scalar(CERTIFIED_MONTH)
                .bind(accounting.tenant_id)
                .bind(accounting.venue.as_str())
                .fetch_optional(held.connection())
                .instrument(crate::boundary::io(1))
                .await?;
            held.finished = true;
            Ok::<_, sqlx::Error>(month)
        };
        tokio::time::timeout(crate::balance_snapshot::CLIENT_DEADLINE, lookup)
            .await
            .map_err(|_| "the certified activation passed the client deadline".to_string())?
            .map_err(|e| format!("the certified activation: {e}"))
    }

    /// The technical-stop audits of `positions` for `/status` on a balance
    /// account (8l-8b2): the cached ones, and every miss in one statement
    /// under the snapshot's client deadline on a connection retired unless
    /// it answered (cached when found). Presentation only: a failed read
    /// shows no audit for the misses.
    pub(crate) async fn tech_stop_audits_for(
        &self,
        positions: &[robson_domain::PositionId],
    ) -> std::collections::HashMap<
        robson_domain::PositionId,
        crate::position_manager::TechStopAuditSummary,
    > {
        let mut audits = std::collections::HashMap::new();
        let mut missing = Vec::new();
        {
            let cached = self.tech_stop_audits.read().await;
            for id in positions {
                match cached.get(id) {
                    Some(audit) => {
                        audits.insert(*id, audit.clone());
                    },
                    None => missing.push(format!("position:{id}")),
                }
            }
        }
        let (Some(pool), Some(tenant), false) =
            (&self.event_log_pool, self.event_log_tenant_id, missing.is_empty())
        else {
            return audits;
        };
        let lookup = async {
            let mut held = crate::ledger_connection::LedgerConnection::new(pool.acquire().await?);
            let rows: Vec<(String, String)> = sqlx::query_as(TECH_STOP_AUDITS)
                .bind(tenant)
                .bind(&missing)
                .fetch_all(held.connection())
                .await?;
            held.finished = true;
            Ok::<_, sqlx::Error>(rows)
        };
        let rows =
            match tokio::time::timeout(crate::balance_snapshot::CLIENT_DEADLINE, lookup).await {
                Ok(Ok(rows)) => rows,
                Ok(Err(error)) => {
                    warn!(%error, "failed to read technical stop audits for /status");
                    return audits;
                },
                Err(_) => {
                    warn!("technical stop audits for /status passed the client deadline");
                    return audits;
                },
            };
        let mut cache = self.tech_stop_audits.write().await;
        for (stream, payload) in rows {
            let Some(id) = stream
                .strip_prefix("position:")
                .and_then(|id| id.parse::<robson_domain::PositionId>().ok())
            else {
                continue;
            };
            let Some(audit) = serde_json::from_str(&payload).ok().and_then(|payload| {
                crate::position_manager::TechStopAuditSummary::from_event_payload(&payload)
            }) else {
                continue;
            };
            cache.insert(id, audit.clone());
            audits.insert(id, audit);
        }
        audits
    }

    /// A pending approval's summary and reservation term on a balance
    /// account: its cost-priced planned risk, else its stop distance times
    /// its quantity, kept exact; one without a stop refuses (its reservation
    /// would be unknown, never zero as on a position account).
    pub(crate) fn balance_pending_reservation(
        position: &robson_domain::Position,
        proposed: &robson_engine::ProposedTrade,
    ) -> Result<(PositionSummary, PendingTerm), String> {
        if position.tech_stop_distance.is_none() {
            return Err(format!(
                "pending approval for {} has no stop: its reservation is unknown",
                position.id
            ));
        }
        let summary = Self::pending_summary(position, proposed);
        let term = match summary.cost_priced_latent_risk {
            Some(planned) => PendingTerm::Planned(planned),
            None => PendingTerm::Distance {
                distance: (summary.entry_price - summary.current_stop).max(Decimal::ZERO),
                quantity: summary.quantity,
            },
        };
        Ok((summary, term))
    }

    /// A final snapshot (S₂) confirming a balance MonthlyHalt decided on a
    /// snapshot of `month`: valid, of that month, exhausted on the halt
    /// basis by its own figures, with its evidence.
    pub(crate) async fn confirm_balance_halt(
        &self,
        accounting: &BalanceAccounting,
        month: NaiveDate,
    ) -> Result<HaltConfirmation, HaltNotConfirmed> {
        let snapshot = self
            .read_balance_snapshot(accounting, self.balance_now(), None)
            .await
            .map_err(HaltNotConfirmed::Invalid)?;
        if !snapshot.valid() {
            return Err(HaltNotConfirmed::Invalid(format!("{:?}", snapshot.invalid)));
        }
        if snapshot.month != month {
            return Err(HaltNotConfirmed::OtherMonth);
        }
        let policy = &self.trading_policy;
        let (Some(halt_basis), Some((consumed, reserved, remaining))) = (
            snapshot.halt_basis,
            halt_figures(|basis| policy.monthly_budget(basis), &snapshot),
        ) else {
            return Err(HaltNotConfirmed::Invalid("no halt figures".to_string()));
        };
        if remaining > Decimal::ZERO {
            return Err(HaltNotConfirmed::NotExhausted);
        }
        Ok(HaltConfirmation {
            month: snapshot.month,
            version: snapshot.version,
            halt_basis,
            consumed,
            reserved,
            remaining,
        })
    }

    /// Latch MonthlyHalt in the confirmed month, after the breaker's lock.
    async fn latch_confirmed(&self, reason: String, confirmed: &HaltConfirmation) -> LatchOutcome {
        self.halt_seam(HaltPoint::BeforeLatch).await;
        let reason = format!("{reason}; {}", confirmed.evidence());
        match self
            .circuit_breaker
            .trigger_halt_in_month(reason.clone(), confirmed.month, &|| self.balance_now())
            .await
        {
            Ok(Some(())) => LatchOutcome::Latched(reason),
            Ok(None) => LatchOutcome::AlreadyHalted,
            Err(moved) => {
                warn!(%moved, "MonthlyHalt not latched: the month ended while it waited");
                crate::metrics::observe_balance_halt_not_confirmed();
                LatchOutcome::NotConfirmed {
                    check: "halt_not_confirmed".to_string(),
                    why: moved,
                }
            },
        }
    }

    /// The admission path's MonthlyDrawdown latch on a balance account
    /// (DESIGN-r6 §4.1 item 4), confirmed by a final snapshot of the
    /// admission's month.
    pub(crate) async fn latch_balance_halt(
        &self,
        accounting: &BalanceAccounting,
        admission: Option<BalanceAdmission>,
        reason: String,
    ) -> LatchOutcome {
        let Some(admission) = admission else {
            warn!("MonthlyDrawdown on a balance account without its snapshot: no halt");
            return LatchOutcome::NotConfirmed {
                check: "halt_not_confirmed".to_string(),
                why: "no admission snapshot".to_string(),
            };
        };
        match self.confirm_balance_halt(accounting, admission.month).await {
            Ok(confirmed) => self.latch_confirmed(reason, &confirmed).await,
            Err(why) => {
                let check = classify_unconfirmed(&admission, &why);
                warn!(?why, check, "budget denial without MonthlyHalt");
                crate::metrics::observe_balance_halt_not_confirmed();
                LatchOutcome::NotConfirmed {
                    check: check.to_string(),
                    why: format!("{why:?}"),
                }
            },
        }
    }

    /// Automatic MonthlyHalt on a balance account (DESIGN-r6 §4.2): S₁
    /// exhausted on the halt basis, confirmed by S₂ of the same month, then
    /// latched in that month after the breaker's lock; positions are closed
    /// only when it latched. The fence and the correction are not read.
    pub(crate) async fn evaluate_balance_halt(&self, accounting: &BalanceAccounting) -> bool {
        let snapshot = match self.read_balance_snapshot(accounting, self.balance_now(), None).await
        {
            Ok(snapshot) if snapshot.valid() => snapshot,
            Ok(snapshot) => {
                error!(reasons = ?snapshot.invalid, "MonthlyHalt not evaluated: the balance snapshot is invalid; open legs keep their stops");
                return false;
            },
            Err(failure) => {
                warn!(%failure, "MonthlyHalt not evaluated: the balance snapshot is unanswered");
                return false;
            },
        };
        let policy = &self.trading_policy;
        match halt_figures(|basis| policy.monthly_budget(basis), &snapshot) {
            Some((_, _, remaining)) if remaining <= Decimal::ZERO => {},
            _ => return false,
        }
        self.halt_seam(HaltPoint::BetweenSnapshots).await;
        let confirmed = match self.confirm_balance_halt(accounting, snapshot.month).await {
            Ok(confirmed) => confirmed,
            Err(why) => {
                warn!(?why, "MonthlyHalt not confirmed by the final snapshot");
                crate::metrics::observe_balance_halt_not_confirmed();
                return false;
            },
        };
        match self
            .latch_confirmed("Monthly budget exhausted on the halt basis".into(), &confirmed)
            .await
        {
            LatchOutcome::Latched(reason) => {
                self.event_bus.send(crate::event_bus::DaemonEvent::MonthlyHaltTriggered {
                    reason,
                    triggered_at: self.balance_now(),
                });
                if let Err(e) = self.panic_close_all().await {
                    error!(error = %e, "MonthlyHalt auto-trigger failed to close positions");
                }
                true
            },
            LatchOutcome::AlreadyHalted | LatchOutcome::NotConfirmed { .. } => false,
        }
    }
}

#[cfg(test)]
#[path = "balance_budget_pg_tests.rs"]
pub(crate) mod pg_tests;

#[cfg(test)]
mod tests {
    use robson_exec::{
        balance_valuation::{sum_rounded_up, LegValue},
        venue::VenueId,
    };
    use rust_decimal_macros::dec;
    use uuid::Uuid;

    use super::*;
    use crate::balance_snapshot::SourceIdentity;

    fn snapshot(halt: Decimal, net: Decimal, latents: &[Decimal]) -> BalanceSnapshot {
        BalanceSnapshot {
            snapshot_id: Uuid::now_v7(),
            month: NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
            read_at: Utc::now(),
            version: 1,
            generation: 0,
            invalid: Vec::new(),
            effective_basis: Some(halt),
            halt_basis: Some(halt),
            correction_closed: false,
            withdrawal_fence: false,
            realized_net: Some(net),
            latent: sum_rounded_up(latents),
            unrealized: Some(Decimal::ZERO),
            marked_inventory: Some(Decimal::ZERO),
            legs: latents
                .iter()
                .map(|latent| LegValue {
                    position_id: Uuid::now_v7(),
                    symbol: "BTCUSDT".into(),
                    governed: Decimal::ONE,
                    latent: Some(*latent),
                    in_flight: false,
                    unresolved: false,
                    holds_nothing: false,
                    entry_price: None,
                    stop_price: dec!(90),
                    unrealized: Decimal::ZERO,
                    marked: Decimal::ZERO,
                })
                .collect(),
            expected_now: None,
            source: SourceIdentity {
                tenant: Uuid::now_v7(),
                venue: VenueId::new(VenueId::BINANCE_SPOT),
                scope: "operated".into(),
                uid: None,
            },
            operated: Vec::new(),
        }
    }

    /// DESIGN-r6 §4.2: the halt basis's remaining is its budget less the
    /// consumed loss and the legs' latents summed exactly and rounded up
    /// once (never the decimal sum, which can round below it); a gain
    /// consumes nothing; no halt basis, no figures.
    #[test]
    fn halt_figures_reserve_the_exact_sum_rounded_up() {
        let thirds = [dec!(33.332334333333333333333333334); 3];
        let reserved = sum_rounded_up(&thirds).unwrap();
        assert!(reserved > thirds.iter().copied().sum::<Decimal>());
        let loss = snapshot(dec!(1980.42), dec!(-60), &thirds);
        assert_eq!(
            halt_figures(|basis| basis * dec!(0.04), &loss),
            Some((dec!(60), reserved, dec!(1980.42) * dec!(0.04) - dec!(60) - reserved))
        );
        let gain = snapshot(dec!(1980.42), dec!(15), &[]);
        assert_eq!(
            halt_figures(|basis| basis * dec!(0.04), &gain),
            Some((Decimal::ZERO, Decimal::ZERO, dec!(79.2168)))
        );
        let mut no_halt_basis = gain;
        no_halt_basis.halt_basis = None;
        assert_eq!(halt_figures(|basis| basis * dec!(0.04), &no_halt_basis), None);
    }

    /// The recorded classification of an unconfirmed MonthlyDrawdown comes
    /// from the decision's snapshot: a corrected budget spent while the halt
    /// basis had budget is the correction's; anything else, including risk
    /// released after a genuine exhaustion, is `halt_not_confirmed`.
    #[test]
    fn an_unconfirmed_drawdown_is_classified_by_its_decision() {
        let admission = |halt_exhausted, corrected| BalanceAdmission {
            producer: None,
            month: NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
            version: 1,
            generation: 0,
            halt_exhausted,
            corrected,
        };
        let not_exhausted = HaltNotConfirmed::NotExhausted;
        assert_eq!(
            classify_unconfirmed(&admission(false, true), &not_exhausted),
            "budget_closed_by_correction"
        );
        assert_eq!(
            classify_unconfirmed(&admission(true, true), &not_exhausted),
            "halt_not_confirmed"
        );
        assert_eq!(
            classify_unconfirmed(&admission(false, false), &not_exhausted),
            "halt_not_confirmed"
        );
        for other in [
            HaltNotConfirmed::OtherMonth,
            HaltNotConfirmed::Invalid("x".into()),
        ] {
            assert_eq!(classify_unconfirmed(&admission(false, true), &other), "halt_not_confirmed");
        }
    }
}

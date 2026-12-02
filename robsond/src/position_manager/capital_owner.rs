//! ADR-0056 step 8l-8c1 (DESIGN-r6 §4.4): on a balance account the engine's
//! capital is the balance snapshot's effective basis, written only by the
//! capital owner. Its stamp mutex (the last applied `(month, version)`) is
//! held across the engine lock by both writers: a snapshot's sync applies a
//! strictly greater stamp and ignores an equal or older one; the arm builds
//! the operator's config with the engine's current capital, so an arm never
//! writes a basis. Every snapshot syncs (admission, MonthlyHalt, `/status`),
//! and so do startup, `/capital/refresh` and the capital observation the
//! price tick's throttle slot asks for (its own task, spawned by the daemon).
//! An invalid snapshot leaves the capital as it was.
use std::sync::atomic::Ordering;

use chrono::{Datelike, NaiveDate};
use robson_domain::RiskConfig;
use rust_decimal::Decimal;
use tracing::{info, warn};

use super::PositionManager;
use crate::balance_snapshot::BalanceSnapshot;

/// Test seam: a delay, then an action, between a snapshot's symbol lookup and
/// its statements.
#[cfg(test)]
pub(crate) type SymbolsSeam = (std::time::Duration, Box<dyn FnOnce() + Send>);

/// What one balance snapshot says about the engine's capital.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CapitalObservation {
    pub(crate) month: NaiveDate,
    pub(crate) version: i64,
    /// The effective basis, when the snapshot is valid.
    pub(crate) basis: Option<Decimal>,
}

impl CapitalObservation {
    pub(crate) fn of(snapshot: &BalanceSnapshot) -> Self {
        Self {
            month: snapshot.month,
            version: snapshot.version,
            basis: if snapshot.valid() {
                snapshot.effective_basis
            } else {
                None
            },
        }
    }
}

/// What a sync did (`robsond_engine_capital_sync_total{result}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CapitalSync {
    /// The basis is now the engine's capital.
    Applied,
    /// An equal or newer stamp is already applied.
    Stale,
    /// No figure: the capital is unchanged.
    Invalid,
    /// Not the current month's snapshot.
    OtherMonth,
    /// A basis the engine refuses (≤ 0, the cutover month's zero basis).
    Refused,
}

impl CapitalSync {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Stale => "stale",
            Self::Invalid => "invalid",
            Self::OtherMonth => "other_month",
            Self::Refused => "refused",
        }
    }
}

fn month_of(at: chrono::DateTime<chrono::Utc>) -> NaiveDate {
    NaiveDate::from_ymd_opt(at.year(), at.month(), 1).expect("the first of a month")
}

impl<E: robson_exec::ExchangePort + 'static, S: robson_store::Store + 'static>
    PositionManager<E, S>
{
    /// A snapshot's sync: valid and of the current month, it applies its
    /// basis when its stamp is strictly greater than the last applied one.
    pub(crate) fn sync_balance_capital(&self, observed: CapitalObservation) -> CapitalSync {
        let result = if observed.month != month_of(self.balance_now()) {
            CapitalSync::OtherMonth
        } else {
            match observed.basis {
                Some(basis) => self.apply_capital_stamp(observed.month, observed.version, basis),
                None => CapitalSync::Invalid,
            }
        };
        crate::metrics::observe_engine_capital_sync(result.label());
        match result {
            CapitalSync::Applied => info!(
                month = %observed.month,
                version = observed.version,
                basis = ?observed.basis,
                "engine capital set from the balance snapshot"
            ),
            CapitalSync::Stale => {},
            _ => warn!(
                month = %observed.month,
                version = observed.version,
                result = result.label(),
                "engine capital unchanged by the balance snapshot"
            ),
        }
        result
    }

    /// A snapshot's sync, its invalid reasons logged first (the result alone
    /// would not say why the capital stayed).
    pub(crate) fn sync_from_snapshot(&self, snapshot: &BalanceSnapshot) -> CapitalSync {
        if !snapshot.valid() {
            warn!(
                month = %snapshot.month,
                version = snapshot.version,
                reasons = ?snapshot.invalid,
                "balance snapshot invalid: engine capital unchanged"
            );
        }
        self.sync_balance_capital(CapitalObservation::of(snapshot))
    }

    /// The owner's critical section: the stamp, then the engine.
    pub(crate) fn apply_capital_stamp(
        &self,
        month: NaiveDate,
        version: i64,
        basis: Decimal,
    ) -> CapitalSync {
        let mut stamp = self.capital_stamp.lock().unwrap();
        if stamp.is_some_and(|applied| (month, version) <= applied) {
            return CapitalSync::Stale;
        }
        let mut engine = self.engine.lock().unwrap();
        match engine.risk_config().with_capital(basis) {
            Ok(config) => {
                engine.update_risk_config(config);
                *stamp = Some((month, version));
                CapitalSync::Applied
            },
            Err(_) => CapitalSync::Refused,
        }
    }

    /// The arm's config on a balance account: the operator's parameters with
    /// the engine's current capital, inside the owner's critical section.
    /// False when the engine's capital cannot carry them (nothing written).
    pub(crate) fn apply_arm_config_keeping_capital(&self, risk_config: RiskConfig) -> bool {
        let _owner = self.capital_stamp.lock().unwrap();
        let mut engine = self.engine.lock().unwrap();
        match risk_config.with_capital(engine.risk_config().capital()) {
            Ok(config) => {
                engine.update_risk_config(config);
                true
            },
            Err(error) => {
                warn!(%error, "arm config not applied: the engine's capital cannot carry it");
                false
            },
        }
    }

    /// Asked by the price tick's throttle slot on a balance account.
    pub(crate) fn request_capital_observation(&self) {
        self.capital_observation_due.store(true, Ordering::Relaxed);
    }

    /// Whether the daemon should spawn a capital observation now (once per
    /// request).
    pub(crate) fn take_capital_observation_due(&self) -> bool {
        self.capital_observation_due.swap(false, Ordering::Relaxed)
    }

    /// One snapshot and its sync (startup, `/capital/refresh`, the tick's
    /// observation): `None` on a position account; `Err` when the snapshot
    /// is unanswered (capital unchanged).
    pub(crate) async fn observe_balance_capital(&self) -> Option<Result<CapitalSync, String>> {
        let accounting = self.balance_accounting()?;
        // A counted operation of its own (8p-O): one snapshot, whatever the
        // legs.
        let observed = crate::operation_observation::job(
            crate::operation_observation::Job::CapitalObservation,
            self.read_snapshot_unsynced(&accounting, self.balance_now(), None),
        )
        .await
        .map(|snapshot| self.sync_from_snapshot(&snapshot));
        if let Err(failure) = &observed {
            crate::metrics::observe_engine_capital_sync("failure");
            warn!(%failure, "balance snapshot unanswered: engine capital unchanged");
        }
        Some(observed)
    }

    /// The arm API's basis on a balance account: the snapshot's effective
    /// basis (the read syncs the engine), refused as closed admissions when
    /// the snapshot gives none. Never written by the arm.
    pub(crate) async fn arm_balance_basis(
        &self,
        accounting: &crate::balance_accounting::BalanceAccounting,
    ) -> crate::error::DaemonResult<Decimal> {
        let snapshot = self
            .read_balance_snapshot(accounting, self.balance_now(), None)
            .await
            .map_err(|failure| crate::error::DaemonError::AdmissionsClosed {
                reason: format!("balance snapshot unanswered: {failure}"),
            })?;
        match CapitalObservation::of(&snapshot).basis {
            Some(basis) => Ok(basis),
            None => Err(crate::error::DaemonError::AdmissionsClosed {
                reason: format!("balance snapshot invalid: {:?}", snapshot.invalid),
            }),
        }
    }

    /// Test seam: `delay`, then `act`, between the snapshot's symbol lookup
    /// and its statements (once).
    #[cfg(test)]
    pub(crate) fn set_snapshot_symbols_seam(
        &self,
        delay: std::time::Duration,
        act: impl FnOnce() + Send + 'static,
    ) {
        *self.snapshot_symbols_seam.lock().unwrap() = Some((delay, Box::new(act)));
    }

    #[cfg(test)]
    pub(crate) async fn after_snapshot_symbols(&self) {
        let seam = self.snapshot_symbols_seam.lock().unwrap().take();
        if let Some((delay, act)) = seam {
            tokio::time::sleep(delay).await;
            act();
        }
    }

    /// The engine's capital now.
    pub(crate) fn engine_capital(&self) -> Decimal {
        self.engine.lock().unwrap().risk_config().capital()
    }
}

#[cfg(test)]
#[path = "capital_owner_tests.rs"]
mod tests;

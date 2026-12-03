//! The cutover certificate's production venue evidence (ADR-0056 C-1b; 8m
//! PLAN-r4 §6.2, the check table C1-C6): [`SpotCutoverEvidence`], built only
//! by the sealed Spot selection's evidence builder on a cutover-mode start's
//! budgeted reads, its certificate context and C6's USD-M read observer.
//!
//! [`CutoverEvidence::venue`] reads every fact fresh, one after the other,
//! under one 20 s deadline (inside the stop's 25 s): the inventory triple
//! (C1, C4, C10, the UID; 32), the operated pair's rules (C1's order types,
//! C3; 20), the commission validated for that triple's UID (C2; 20), the
//! epoch's published clock sample (C5; no request) and the USD-M account
//! (C6, on the USD-M limits). A failed or partial read is its check's
//! failure, never a value. The USD-M read runs under the read owner's
//! closing signal, so a stop never waits on its socket. Nothing here writes.
use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use robson_domain::Symbol;
use tokio::time::Instant;

pub(crate) use crate::cutover_report::UsdmReadObserver;
use crate::{
    balance_accounting::BalanceAccounting,
    cutover_certificate::CutoverEvidence,
    cutover_report::VenueFacts,
    venue_clock_http::TimeError,
    venue_clock_owner::reads::{self, CostContext, ReadReceipt, SpotReads},
};

/// One report read's shared deadline: inside the stop's 25 s.
pub(crate) const VENUE_BOUND: Duration = Duration::from_secs(20);

/// The Spot daemon's certificate evidence (C-1b §1).
pub(crate) struct SpotCutoverEvidence {
    reads: SpotReads,
    costs: CostContext,
    usdm: Option<Arc<dyn UsdmReadObserver>>,
}

impl SpotCutoverEvidence {
    /// The evidence on a cutover-mode start's reads, for the accounting
    /// context and operated pair its certificate runs on (C2's identity
    /// without a UID, built once), with C6's observer.
    pub(crate) fn new(
        reads: SpotReads,
        accounting: &BalanceAccounting,
        symbol: &Symbol,
        usdm: Option<Arc<dyn UsdmReadObserver>>,
    ) -> Self {
        Self {
            reads,
            costs: CostContext::of(accounting, symbol),
            usdm,
        }
    }

    /// C6: the observer's counts, ended by the read owner's closing signal or
    /// the shared deadline, whichever comes first.
    async fn usdm(&self, deadline: Instant) -> Result<[usize; 3], String> {
        let Some(observer) = &self.usdm else {
            return Err("usdm_observer_missing".into());
        };
        let closing = self.reads.closing();
        tokio::select! {
            biased;
            () = closing.cancelled() => Err("usdm_read_cancelled: the daemon is stopping".into()),
            () = tokio::time::sleep_until(deadline) => {
                Err("usdm_read_expired: the report's deadline passed".into())
            },
            open = observer.open() => open,
        }
    }
}

fn failed(read: &str, error: TimeError) -> String {
    format!("{read}: {error:?}")
}

#[async_trait]
impl CutoverEvidence for SpotCutoverEvidence {
    async fn venue(&self) -> VenueFacts {
        let deadline = Instant::now() + VENUE_BOUND;
        let triple = self.reads.inventory(deadline).await;
        let account = triple
            .map_err(|error| failed("inventory", error))
            .and_then(|triple| reads::inventory_observation(&triple));
        let rules = self.reads.rules(deadline).await.map_err(|error| failed("rules", error));
        let order_types = rules.as_ref().map_err(Clone::clone).and_then(reads::order_types);
        let rules = order_types.as_ref().map(|_| ()).map_err(Clone::clone);
        // C2 binds the UID of this call's own ACCOUNT receipt; without it there
        // is no identity to read for, and no other ACCOUNT request is sent.
        let costs = match &account {
            Ok(account) => match account.uid.parse::<u64>() {
                Ok(uid) => self.reads.certificate_costs(&self.costs, uid, deadline).await,
                Err(_) => Err(format!("c2_needs_the_account: uid {} unparsable", account.uid)),
            },
            Err(error) => Err(format!("c2_needs_the_account: {error}")),
        };
        let clock = self.reads.clock_bound();
        let usdm = self.usdm(deadline).await;
        VenueFacts::new(account, order_types, costs, rules, clock, usdm)
    }

    async fn account(&self, deadline: Instant) -> Result<ReadReceipt, TimeError> {
        self.reads.account_observation(deadline).await
    }

    fn still_holds(&self, receipt: &ReadReceipt) -> Result<(), TimeError> {
        self.reads.still_holds(receipt)
    }
}

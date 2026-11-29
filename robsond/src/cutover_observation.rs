//! The cutover certificate's two completion observations (ADR-0056 step
//! 8m-5a; 8m PLAN-r4 §6.4): O1 after tx2 and O2 immediately before
//! completion, each one budgeted ACCOUNT read signed on its own fresh TIME
//! sample ([`SpotReads::account_observation`], weight 21), O2 sent at least
//! 5 s after O1's receipt on the monotonic clock. Each must show the run's
//! stored UID, the quote asset's free + locked within 0.01 of the run's
//! `quote_total`, the base asset listed once with free and locked 0 (C4's
//! subset an ACCOUNT read can show) and valid clock evidence of this
//! process's epoch: a sample with u ≤ 1 s, both brackets in one epoch and
//! domain, EOF ≤ 60 s from the handoff and no wall step. Each is stored as
//! 8l-1 stores observations ([`Observed`]: cut and send floored, receipt and
//! end ceiled to the microsecond); its cut is `send − u`.
//!
//! [`Observations`] hands 8m-5b the anchor's cut (O2's), O2's observation and
//! the hull [O1's interval start, O2's interval end]. Any failure refuses
//! with the run's abandon reason; nothing here writes or reads the database,
//! and no `venue_accounts` row is needed: the expected UID is the run's.
//! Inert: no production caller before 8m-5b's completion.
use std::time::Duration;

use chrono::{DateTime, Utc};
use robson_connectors::binance::spot::{
    SpotAccount, SpotAccountBalance, SpotPreparedRead, SpotReadBody,
};
use robson_domain::Symbol;
use robson_exec::venue_ledger::exact_add;
use rust_decimal::Decimal;
use tokio::time::Instant;
use uuid::Uuid;

use crate::{
    balance_reconciliation::{account_u, ObservationInterval},
    venue_clock_http::TimeError,
    venue_clock_owner::reads::{Read, ReadBody, ReadReceipt, SpotReads},
    venue_ledger_store::cash::writer::Observed,
};

/// O2 is sent at least 5 s after O1's receipt, on the receipts' ticks.
const SPACING_NS: i128 = 5_000_000_000;
/// Each observation's total against the run's, and O1's against O2's.
pub(crate) const TOLERANCE: Decimal = rust_decimal_macros::dec!(0.01);
/// u ≤ 1 s: u2 ≤ 2 s, as a published sample's bound.
const U2_LIMIT: i128 = 2_000_000_000;
/// From the first poll's handoff to EOF, as the receipt's own check.
const RECEIPT_LIMIT: Duration = Duration::from_secs(60);
/// One observation's deadline; the read owner caps it at 12 s too.
const OBSERVATION_BOUND: Duration = Duration::from_secs(12);

/// The venue side of one observation: PS-6's read owner in production,
/// fixtures in tests. It adds no capability: both methods are the owner's.
pub(crate) trait ObservationVenue {
    /// One ACCOUNT read on a fresh on-demand sample (21).
    async fn account(&self, deadline: Instant) -> Result<ReadReceipt, TimeError>;

    /// The receipt's EOF check applied again now: it only refuses.
    fn still_holds(&self, receipt: &ReadReceipt) -> Result<(), TimeError>;
}

impl ObservationVenue for SpotReads {
    async fn account(&self, deadline: Instant) -> Result<ReadReceipt, TimeError> {
        self.account_observation(deadline).await
    }

    fn still_holds(&self, receipt: &ReadReceipt) -> Result<(), TimeError> {
        SpotReads::still_holds(self, receipt)
    }
}

/// What every observation must show, from the pending run and this process.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Expected<'a> {
    /// `venue_cutovers.uid`.
    pub(crate) uid: &'a str,
    /// `venue_cutovers.quote_total`.
    pub(crate) quote_total: Decimal,
    /// This process's epoch: both brackets of each receipt are its.
    pub(crate) epoch: Uuid,
    /// The operated pair: its base and quote assets, nothing else read.
    pub(crate) pair: &'a Symbol,
}

/// Why the observations refuse; the run is then abandoned with
/// [`Self::abandon_reason`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObservationRefusal {
    /// The read owner gave no receipt.
    Read,
    /// Not one whole 200 ACCOUNT answer.
    Partial,
    /// The body's UID is not the run's.
    Uid,
    /// The quote row is missing, repeated or negative, or its sum not exact.
    Quote,
    /// The quote total is more than 0.01 from the run's.
    Total,
    /// The base row is missing or repeated, or free or locked is not 0.
    Base,
    /// No sample, u above 1 s, another epoch or domain, an EOF over 60 s
    /// from the handoff, a wall step, a shared sample, or an unrepresentable
    /// time.
    Clock,
    /// O2's receipt no longer holds now.
    Stale,
    /// O2 was sent less than 5 s after O1's receipt (monotonic).
    Spacing,
    /// O1's and O2's totals differ by more than 0.01.
    Disagree,
}

impl ObservationRefusal {
    /// The run's `abandon_reason` (migration 55's closed set).
    pub(crate) fn abandon_reason(self) -> &'static str {
        match self {
            Self::Read | Self::Partial | Self::Uid | Self::Quote | Self::Base => {
                "observation_failed"
            },
            Self::Total | Self::Disagree => "observations_disagree",
            Self::Clock | Self::Stale | Self::Spacing => "clock_invalid",
        }
    }
}

/// One of O1 and O2: its receipt, interval, stored times and quote total.
#[derive(Debug)]
pub(crate) struct Observation {
    uid: String,
    pub(crate) receipt: ReadReceipt,
    pub(crate) interval: ObservationInterval,
    pub(crate) observed: Observed,
    pub(crate) u_ns: i64,
    pub(crate) sample_id: Uuid,
    pub(crate) epoch_id: Uuid,
    pub(crate) quote_total: Decimal,
}

impl Observation {
    pub(crate) fn uid(&self) -> &str {
        &self.uid
    }

    /// The receipt's EOF check again now (8m-5b: immediately before its
    /// transaction).
    pub(crate) fn still_holds(
        &self,
        venue: &impl ObservationVenue,
    ) -> Result<(), ObservationRefusal> {
        venue.still_holds(&self.receipt).map_err(|_| ObservationRefusal::Stale)
    }
}

/// O1 and O2, qualified together: what completion writes.
#[derive(Debug)]
pub(crate) struct Observations {
    pub(crate) o1: Observation,
    pub(crate) o2: Observation,
}

impl Observations {
    /// The anchor's and activation basis's `as_of` and the opening
    /// checkpoint's cut: O2's `send − u`, floored.
    pub(crate) fn cut(&self) -> DateTime<Utc> {
        self.o2.observed.cut
    }

    /// The anchor's hull `[depends_start, depends_end]`: O1's interval start
    /// and O2's interval end, as stored.
    pub(crate) fn hull(&self) -> (DateTime<Utc>, DateTime<Utc>) {
        (self.o1.observed.cut, self.o2.observed.end)
    }
}

/// O1 then O2 through `venue`: O2 sent at least 5 s after O1 returned, then
/// qualified with O1 and its receipt judged again. O1's is not: O2's own
/// on-demand sample replaces O1's, so O1 rests on its EOF check.
pub(crate) async fn observe_both(
    venue: &impl ObservationVenue,
    expected: &Expected<'_>,
) -> Result<Observations, ObservationRefusal> {
    let o1 = observe(venue, expected).await?;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let o2 = observe(venue, expected).await?;
    let observations = pair(o1, o2)?;
    observations.o2.still_holds(venue)?;
    Ok(observations)
}

/// One observation through `venue`, qualified against `expected`.
pub(crate) async fn observe(
    venue: &impl ObservationVenue,
    expected: &Expected<'_>,
) -> Result<Observation, ObservationRefusal> {
    let receipt = venue.account(Instant::now() + OBSERVATION_BOUND).await;
    observation(receipt.map_err(|_| ObservationRefusal::Read)?, expected)
}

/// One receipt against `expected`: the whole ACCOUNT answer, the UID, the
/// clock evidence, the base row, then the quote total.
pub(crate) fn observation(
    receipt: ReadReceipt,
    expected: &Expected<'_>,
) -> Result<Observation, ObservationRefusal> {
    use ObservationRefusal as R;
    let ReadBody::Closed(SpotReadBody::Account(account)) = &receipt.body else {
        return Err(R::Partial);
    };
    if receipt.read != Read::Closed(SpotPreparedRead::Account) || receipt.status != 200 {
        return Err(R::Partial);
    }
    let uid = account.uid.to_string();
    if uid != expected.uid {
        return Err(R::Uid);
    }
    let (sample_id, u2) = receipt.sample.ok_or(R::Clock)?;
    let (interval, u_ns) = evidence(&receipt, u2, expected.epoch).ok_or(R::Clock)?;
    let observed = Observed::new(interval, u_ns).ok_or(R::Clock)?;
    let quote_total = holdings(account, expected.pair)?;
    let off = quote_total.checked_sub(expected.quote_total);
    if off.is_none_or(|off| off.abs() > TOLERANCE) {
        return Err(R::Total);
    }
    Ok(Observation {
        uid,
        receipt,
        interval,
        observed,
        u_ns,
        sample_id,
        epoch_id: expected.epoch,
        quote_total,
    })
}

/// O1 and O2 together: O2's send at least 5 s after O1's receipt in one
/// epoch and domain, no wall step between them, two samples, and totals
/// within 0.01 of each other.
pub(crate) fn pair(o1: Observation, o2: Observation) -> Result<Observations, ObservationRefusal> {
    use ObservationRefusal as R;
    let (received, sent) = (&o1.receipt.receive, &o2.receipt.send);
    let gap = sent.before_ns.checked_sub(received.after_ns);
    if received.domain != sent.domain
        || received.epoch != sent.epoch
        || gap.is_none_or(|gap| gap < SPACING_NS)
    {
        return Err(R::Spacing);
    }
    if received.wall_agrees(sent) != Ok(true) || o1.sample_id == o2.sample_id {
        return Err(R::Clock);
    }
    // Implied by the above; the anchor's hull CHECK needs it.
    if o1.observed.cut > o2.observed.cut {
        return Err(R::Clock);
    }
    let apart = o1.quote_total.checked_sub(o2.quote_total);
    if apart.is_none_or(|apart| apart.abs() > TOLERANCE) {
        return Err(R::Disagree);
    }
    Ok(Observations { o1, o2 })
}

/// The receipt's clock evidence as it carries it: u ≤ 1 s, both brackets of
/// `epoch` in one domain, EOF ≤ 60 s from the handoff, no wall step between
/// send and receive; then 8k-2's interval and its `u`.
fn evidence(receipt: &ReadReceipt, u2: i128, epoch: Uuid) -> Option<(ObservationInterval, i64)> {
    let (send, receive) = (&receipt.send, &receipt.receive);
    if !(0..=U2_LIMIT).contains(&u2)
        || send.epoch != epoch
        || receive.epoch != epoch
        || send.domain != receive.domain
    {
        return None;
    }
    let age = receive.end_tick().ok()?.elapsed_since(&receipt.handoff).ok()?;
    if age > RECEIPT_LIMIT || send.wall_agrees(receive) != Ok(true) {
        return None;
    }
    let interval = ObservationInterval::from_account(send, receive, u2)?;
    let u_ns = account_u(u2).and_then(|u| i64::try_from(u).ok())?;
    Some((interval, u_ns))
}

/// The base row listed once at zero, then the quote row's free + locked from
/// its one row, both ≥ 0 and summed exactly (never zero-filled).
fn holdings(account: &SpotAccount, pair: &Symbol) -> Result<Decimal, ObservationRefusal> {
    let mut base = rows(account, pair.base());
    match (base.next(), base.next()) {
        (Some(row), None) if row.free.is_zero() && row.locked.is_zero() => {},
        _ => return Err(ObservationRefusal::Base),
    }
    let mut quote = rows(account, pair.quote());
    match (quote.next(), quote.next()) {
        (Some(row), None) if row.free >= Decimal::ZERO && row.locked >= Decimal::ZERO => {
            exact_add(row.free, row.locked).ok()
        },
        _ => None,
    }
    .ok_or(ObservationRefusal::Quote)
}

/// `asset`'s rows of the body, as listed (one is well formed).
fn rows<'a>(
    account: &'a SpotAccount,
    asset: &'a str,
) -> impl Iterator<Item = &'a SpotAccountBalance> {
    account.balances.iter().filter(move |row| row.asset == asset)
}

#[cfg(all(test, feature = "postgres"))]
#[path = "cutover_observation_tests.rs"]
mod tests;

//! The Spot month's validity (8p PLAN-r3 §6.8), before any engine update.
//! One read-only snapshot, with the current revision's input digest and
//! both of the established settlement and cash readers.
use chrono::{DateTime, Datelike as _, Utc};
use rust_decimal::Decimal;
use sqlx::{Connection as _, PgPool};
use tracing::Instrument as _;
use uuid::Uuid;

use super::{bounded, io, Failure};
use crate::{
    balance_accounting::{BalanceAccounting, BOUNDS},
    event_streams::EventStreams,
    ledger_connection::LedgerConnection,
    venue_ledger_store::{
        cash::{read_cash_state, CashQuery, CashState},
        settlement::{read_settlement, CommissionAssets, SettlementBarrier, SettlementQuery},
    },
};

/// FACTS's parts, which the balance snapshot (8l-8a2) composes into its own
/// FACTS′ around the same final select.
pub(crate) const FACTS_HEAD: &str = include_str!("validity_head.sql");
pub(crate) const FACTS_DIGEST: &str = include_str!("digest.sql");
pub(crate) const FACTS_TAIL: &str = include_str!("validity_tail.sql");

const FACTS: &str = concat!(
    include_str!("validity_head.sql"),
    include_str!("digest.sql"),
    include_str!("validity_tail.sql")
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Invalid {
    Uncertified,
    Model,
    BoundaryPending,
    ChangedInputs,
    MissingReset,
    Basis,
    Settlement,
    Cash,
    Suspended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Validity {
    pub(crate) invalid: Option<Invalid>,
    pub(crate) effective_basis: Option<Decimal>,
    pub(crate) halt_basis: Option<Decimal>,
    pub(crate) correction_closed: bool,
}

#[derive(sqlx::FromRow)]
pub(crate) struct Facts {
    activation_month: Option<chrono::NaiveDate>,
    activation_basis: Option<Decimal>,
    snapshot_state: Option<String>,
    effective_basis: Option<Decimal>,
    reset_basis: Option<Decimal>,
    reset_landed: bool,
    correction_closed: bool,
    anchor_id: Option<Uuid>,
    anchor_as_of: Option<DateTime<Utc>>,
    digest_matches: bool,
    capital_base: Option<Decimal>,
    model_ok: bool,
    suspended: bool,
}

pub(crate) fn qualify(
    facts: Facts,
    query: &SettlementQuery<'_>,
    settlement: SettlementBarrier,
    cash: CashState,
) -> Validity {
    let mut basis = None;
    let mut halt = None;
    let current = query.month == query.now.date_naive().with_day(1).expect("month has a first day");
    let invalid = (|| {
        let activation = facts
            .activation_month
            .filter(|m| *m <= query.month)
            .ok_or(Invalid::Uncertified)?;
        if activation == query.month {
            basis = facts.activation_basis;
            halt = basis;
        } else {
            basis = facts.effective_basis.map(|basis| basis.max(Decimal::ZERO));
            halt = facts.reset_basis;
            if facts.snapshot_state.as_deref() != Some("complete") {
                return Err(Invalid::BoundaryPending);
            }
            if !facts.digest_matches
                || cash.expected.anchor != facts.anchor_id.zip(facts.anchor_as_of)
                || cash.expected.value.is_none()
                || cash.expected.impaired
            {
                return Err(Invalid::ChangedInputs);
            }
            if !facts.reset_landed {
                return Err(Invalid::MissingReset);
            }
        }
        if !facts.model_ok {
            return Err(Invalid::Model);
        }
        if basis.is_none_or(|b| b <= Decimal::ZERO) || facts.capital_base != basis {
            return Err(Invalid::Basis);
        }
        if facts.suspended {
            return Err(Invalid::Suspended);
        }
        if settlement.month_invalid() || (current && !settlement.settled()) {
            return Err(Invalid::Settlement);
        }
        if cash.open_missing || (current && (!cash.defined_now || cash.impaired_now)) {
            return Err(Invalid::Cash);
        }
        Ok(())
    })()
    .err();
    Validity {
        invalid,
        effective_basis: basis,
        halt_basis: halt,
        correction_closed: facts.correction_closed,
    }
}

pub(crate) async fn read(
    pool: &PgPool,
    accounting: &BalanceAccounting,
    streams: &EventStreams,
    month: chrono::NaiveDate,
    now: DateTime<Utc>,
    assets: &[CommissionAssets<'_>],
) -> Result<Validity, Failure> {
    if month.day() != 1 {
        return Err("boundary validity requires the first day of a UTC month".into());
    }
    let b = month.and_hms_opt(0, 0, 0).expect("midnight").and_utc();
    let query = SettlementQuery {
        tenant_id: accounting.tenant_id,
        venue: &accounting.venue,
        month,
        now,
        assets,
    };
    bounded(async {
        let mut held = LedgerConnection::new(pool.acquire().await?);
        let mut tx = held
            .connection()
            .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .instrument(io(2))
            .await?;
        sqlx::query(BOUNDS).execute(&mut *tx).instrument(io(1)).await?;
        let mut facts: Facts = sqlx::query_as(FACTS)
            .bind(query.tenant_id)
            .bind(query.venue.as_str())
            .bind(month)
            .bind(b)
            .bind(super::reset_command_id(query.venue.as_str(), month.year(), month.month()))
            .bind(format!("system:month_boundary:{}", month.format("%Y-%m")))
            .fetch_one(&mut *tx)
            .instrument(io(1))
            .await?;
        let settlement = read_settlement(&mut tx, &query).instrument(io(1)).await?;
        let cash = read_cash_state(&mut tx, &CashQuery {
            tenant_id: query.tenant_id,
            venue: query.venue,
            t: b,
            now,
            assets,
        })
        .instrument(io(1))
        .await?;
        facts.suspended |= streams.month_suspended(month.year(), month.month());
        let validity = qualify(facts, &query, settlement, cash);
        tx.commit().instrument(io(3)).await?;
        held.finished = true;
        Ok::<_, Failure>(validity)
    })
    .await
}

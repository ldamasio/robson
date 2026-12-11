//! ADR-0056 step 8l-8c2 (DESIGN-r6 §4.3): what one balance admission's
//! snapshot hands its consumers. `AdmissionSnapshot` is built only from a
//! valid snapshot of a bound account (its uid read); the admission's
//! RiskContext, its journal `EntryDecision` and its sizing `BasisInput` all
//! come from that one value, so they share its snapshot id, version and
//! generation. `basis_input` maps the 8o composition's `PreparedBinding` to
//! the snapshot only when the binding is of the same accounting version and
//! the same account (tenant, venue, scope, uid), its preparation id is set
//! and its symbol is one the snapshot operated; sizing's own identity checks
//! then hold against an account the snapshot proved.
use chrono::{DateTime, NaiveDate, Utc};
use robson_exec::{
    balance_sizing::{BasisInput, ObservationRef, PreparedBinding},
    order_journal::EntryDecision,
};
use rust_decimal::Decimal;
use uuid::Uuid;

use crate::balance_snapshot::{BalanceSnapshot, SourceIdentity};

/// One valid snapshot of a bound account, as its admission's producers read
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AdmissionSnapshot {
    pub(crate) snapshot_id: Uuid,
    pub(crate) month: NaiveDate,
    pub(crate) version: i64,
    pub(crate) generation: u64,
    pub(crate) effective_basis: Decimal,
    pub(crate) read_at: DateTime<Utc>,
    pub(crate) source: SourceIdentity,
    /// The symbols the snapshot valued and settled.
    pub(crate) operated: Vec<String>,
}

impl AdmissionSnapshot {
    /// `None` unless the snapshot is valid, has an effective basis and read
    /// its account's uid.
    pub(crate) fn of(snapshot: &BalanceSnapshot) -> Option<Self> {
        if !snapshot.valid() || snapshot.source.uid.is_none() {
            return None;
        }
        Some(Self {
            snapshot_id: snapshot.snapshot_id,
            month: snapshot.month,
            version: snapshot.version,
            generation: snapshot.generation,
            effective_basis: snapshot.effective_basis?,
            read_at: snapshot.read_at,
            source: snapshot.source.clone(),
            operated: snapshot.operated.clone(),
        })
    }
}

/// Why a binding is not this snapshot's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProducerRefusal {
    Version,
    Tenant,
    Venue,
    Scope,
    Uid,
    Preparation,
    Symbol,
}

/// The journal's decision for this admission (8l-7's strict commit and
/// authorization).
pub(crate) fn entry_decision(snapshot: &AdmissionSnapshot) -> EntryDecision {
    EntryDecision {
        version: snapshot.version,
        generation: snapshot.generation,
    }
}

/// The sizing basis for `binding`, refused unless every identity holds.
pub(crate) fn basis_input(
    snapshot: &AdmissionSnapshot,
    binding: &PreparedBinding,
) -> Result<BasisInput, ProducerRefusal> {
    let account = &binding.account;
    let source = &snapshot.source;
    if u64::try_from(snapshot.version).ok() != Some(binding.accounting_version) {
        return Err(ProducerRefusal::Version);
    }
    if account.tenant() != source.tenant {
        return Err(ProducerRefusal::Tenant);
    }
    if account.venue() != &source.venue {
        return Err(ProducerRefusal::Venue);
    }
    if account.scope() != source.scope {
        return Err(ProducerRefusal::Scope);
    }
    if source.uid.as_deref() != Some(account.uid().to_string().as_str()) {
        return Err(ProducerRefusal::Uid);
    }
    if binding.preparation_id.is_nil() {
        return Err(ProducerRefusal::Preparation);
    }
    let pair = account.symbol().as_pair();
    if !snapshot.operated.contains(&pair) {
        return Err(ProducerRefusal::Symbol);
    }
    Ok(BasisInput {
        amount: snapshot.effective_basis,
        month: snapshot.month,
        observation: ObservationRef {
            binding: binding.clone(),
            observation_id: snapshot.snapshot_id,
            source_generation: snapshot.generation,
            original_as_of: snapshot.read_at,
        },
    })
}

#[cfg(test)]
#[path = "admission_snapshot_tests.rs"]
mod tests;

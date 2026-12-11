//! 8l-8c2 proofs (DESIGN-r6 §4.3, §6 8l-8c test 5): the producers come from
//! one valid snapshot of a bound account; a binding of another accounting
//! version, tenant, venue, scope or uid, a nil preparation or a symbol the
//! snapshot did not operate refuses; one admission's RiskContext,
//! `EntryDecision` and `BasisInput` share its snapshot.
use anyhow::{anyhow, ensure, Result};
use chrono::{NaiveDate, TimeZone as _, Utc};
use robson_domain::Symbol;
use robson_exec::{
    balance_costs::CostIdentity, balance_sizing::PreparedBinding, order_journal::EntryDecision,
    venue::VenueId,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sqlx::PgPool;
use uuid::Uuid;

use super::{basis_input, entry_decision, AdmissionSnapshot, ProducerRefusal};
use crate::{
    balance_snapshot::{pg_tests::Rig, BalanceSnapshot, SnapshotInvalid, SourceIdentity},
    position_manager::balance_budget::pg_tests::{balance_manager, in_december, leg},
};

const TENANT: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0042);

fn snapshot() -> BalanceSnapshot {
    BalanceSnapshot {
        snapshot_id: Uuid::now_v7(),
        month: NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
        read_at: Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap(),
        version: 3,
        generation: 7,
        invalid: Vec::new(),
        effective_basis: Some(dec!(1805)),
        halt_basis: Some(dec!(1805)),
        correction_closed: false,
        withdrawal_fence: false,
        realized_net: Some(Decimal::ZERO),
        latent: Some(Decimal::ZERO),
        unrealized: Some(Decimal::ZERO),
        marked_inventory: Some(Decimal::ZERO),
        legs: Vec::new(),
        expected_now: Some(dec!(1805)),
        source: SourceIdentity {
            tenant: TENANT,
            venue: VenueId::new(VenueId::BINANCE_SPOT),
            scope: "operated".into(),
            uid: Some("4242".into()),
        },
        operated: vec!["BTCUSDT".into()],
    }
}

fn binding() -> PreparedBinding {
    PreparedBinding {
        account: CostIdentity::new(
            TENANT,
            VenueId::new(VenueId::BINANCE_SPOT),
            "operated".into(),
            4242,
            Symbol::from_pair("BTCUSDT").unwrap(),
        )
        .unwrap(),
        preparation_id: Uuid::now_v7(),
        accounting_version: 3,
    }
}

fn with_account(tenant: Uuid, venue: &str, scope: &str, uid: u64, pair: &str) -> PreparedBinding {
    PreparedBinding {
        account: CostIdentity::new(
            tenant,
            VenueId::new(venue),
            scope.into(),
            uid,
            Symbol::from_pair(pair).unwrap(),
        )
        .unwrap(),
        ..binding()
    }
}

/// Only a valid snapshot with an effective basis and its account's uid
/// gives an AdmissionSnapshot.
#[test]
fn an_admission_snapshot_needs_a_valid_bound_read() {
    assert!(AdmissionSnapshot::of(&snapshot()).is_some());
    let invalid = BalanceSnapshot {
        invalid: vec![SnapshotInvalid::Pending],
        ..snapshot()
    };
    assert!(AdmissionSnapshot::of(&invalid).is_none());
    let unbound = BalanceSnapshot {
        source: SourceIdentity { uid: None, ..snapshot().source },
        ..snapshot()
    };
    assert!(AdmissionSnapshot::of(&unbound).is_none());
    let no_basis = BalanceSnapshot { effective_basis: None, ..snapshot() };
    assert!(AdmissionSnapshot::of(&no_basis).is_none());
}

/// The producers carry the snapshot's identity: the decision its version
/// and generation, the basis its amount, month, id, generation and time,
/// with the binding as given.
#[test]
fn the_producers_carry_the_snapshot() {
    let read = snapshot();
    let admission = AdmissionSnapshot::of(&read).unwrap();
    assert_eq!(entry_decision(&admission), EntryDecision { version: 3, generation: 7 });
    let binding = binding();
    let basis = basis_input(&admission, &binding).unwrap();
    assert_eq!(basis.amount, dec!(1805));
    assert_eq!(basis.month, read.month);
    assert_eq!(basis.observation.binding, binding);
    assert_eq!(basis.observation.observation_id, read.snapshot_id);
    assert_eq!(basis.observation.source_generation, 7);
    assert_eq!(basis.observation.original_as_of, read.read_at);
}

/// DESIGN-r6 §6 8l-8c test 5: every identity refuses on its own.
#[test]
fn every_identity_refuses_on_its_own() {
    let admission = AdmissionSnapshot::of(&snapshot()).unwrap();
    let refused = |binding: PreparedBinding| basis_input(&admission, &binding).unwrap_err();
    assert_eq!(
        refused(PreparedBinding { accounting_version: 4, ..binding() }),
        ProducerRefusal::Version
    );
    assert_eq!(
        refused(with_account(Uuid::now_v7(), VenueId::BINANCE_SPOT, "operated", 4242, "BTCUSDT")),
        ProducerRefusal::Tenant
    );
    assert_eq!(
        refused(with_account(TENANT, "binance:usdm", "operated", 4242, "BTCUSDT")),
        ProducerRefusal::Venue
    );
    assert_eq!(
        refused(with_account(TENANT, VenueId::BINANCE_SPOT, "other", 4242, "BTCUSDT")),
        ProducerRefusal::Scope
    );
    assert_eq!(
        refused(with_account(TENANT, VenueId::BINANCE_SPOT, "operated", 4243, "BTCUSDT")),
        ProducerRefusal::Uid
    );
    assert_eq!(
        refused(PreparedBinding { preparation_id: Uuid::nil(), ..binding() }),
        ProducerRefusal::Preparation
    );
    assert_eq!(
        refused(with_account(TENANT, VenueId::BINANCE_SPOT, "operated", 4242, "ETHUSDT")),
        ProducerRefusal::Symbol
    );
    // A version that does not fit the binding's u64 refuses as a version.
    let negative = AdmissionSnapshot { version: -1, ..admission.clone() };
    let binding = PreparedBinding {
        accounting_version: u64::MAX,
        ..binding()
    };
    assert_eq!(basis_input(&negative, &binding).unwrap_err(), ProducerRefusal::Version);
}

/// DESIGN-r6 §6 8l-8c test 5 on the ledger: one admission's RiskContext,
/// EntryDecision and BasisInput share its one snapshot (its id, version,
/// generation and basis); the snapshot operated the marked symbol and the
/// legs' symbols.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn one_admission_one_snapshot(pool: PgPool) -> Result<()> {
    let rig = Rig::new(pool).await?;
    leg(&rig, dec!(10)).await?;
    let (manager, _) = balance_manager(&rig, in_december(), Some(rig.pool.clone())).await?;
    let (context, admission) =
        manager.build_admission_context().await.map_err(|e| anyhow!("{e}"))?;
    let admission = admission.ok_or_else(|| anyhow!("a balance admission"))?;
    let producer = admission.producer.clone().ok_or_else(|| anyhow!("a producer"))?;
    ensure!(producer.version == admission.version && producer.generation == admission.generation);
    ensure!(producer.month == admission.month && producer.effective_basis == context.capital);
    ensure!(
        producer.operated.contains(&"BTCUSDT".to_string())
            && producer.operated.contains(&"ETHUSDT".to_string()),
        "{:?}",
        producer.operated
    );
    let decision = entry_decision(&producer);
    ensure!(
        decision
            == EntryDecision {
                version: admission.version,
                generation: admission.generation
            }
    );
    let binding = PreparedBinding {
        account: CostIdentity::new(
            rig.tenant,
            VenueId::new(VenueId::BINANCE_SPOT),
            rig.accounting.account_scope.clone(),
            4242,
            Symbol::from_pair("BTCUSDT").unwrap(),
        )
        .map_err(|e| anyhow!("{e:?}"))?,
        preparation_id: Uuid::now_v7(),
        accounting_version: u64::try_from(admission.version)?,
    };
    let basis = basis_input(&producer, &binding).map_err(|e| anyhow!("{e:?}"))?;
    ensure!(basis.observation.observation_id == producer.snapshot_id);
    ensure!(basis.observation.source_generation == admission.generation);
    ensure!(basis.amount == context.capital);
    Ok(())
}

/// DESIGN-r6 §4.3's source fence: the balance admission reads one snapshot
/// and builds its producer from that same value.
#[test]
fn the_admission_builds_its_producer_from_its_one_snapshot() {
    let budget = include_str!("balance_budget.rs");
    let start = budget.find("pub(crate) async fn balance_risk_context").unwrap();
    let body = &budget[start..start + budget[start..].find("\n    }\n").unwrap()];
    assert_eq!(body.matches("read_balance_snapshot(").count(), 1);
    assert_eq!(body.matches("AdmissionSnapshot::of(&snapshot)").count(), 1);
}

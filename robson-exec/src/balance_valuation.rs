//! Valuation of a balance-account venue's open legs (ADR-0056 8l-6d2; 8l
//! PLAN-r4 §6.1; v16 §3.3.2, §3.7.3, §3.7.4, §3.8.3, §3.9.1, §4.2), in exact
//! decimal arithmetic. Pure and inert: no I/O, and no production caller until
//! 8l-8's snapshot composes it with 8l-6b's cohort net and 8l-2's barrier.
//!
//! Per open leg, with G = X − consumed, v = C / Q (VWAP), f = taker_bps / 10⁴,
//! AF(t) = t × (1 − gap_bps / 10⁴), R̂ the remainder reserve and a the
//! admission charge:
//!
//! ```text
//! λ(t)       = G × max(0, v − AF(t)) + f × G × (v + AF(t)) + min(G, R̂) × AF(t) × (1 − f)
//! latent     = the largest of: λ(t) for t in T = {target trigger} ∪ {every non-terminal stop's
//!              trigger}; a while the entry is in flight; G × mark while unresolved
//! unrealized = G × (mark − v)
//! marked     = G × mark
//! ```
//!
//! λ is the canonical latent price (`latent_risk_per_unit_at_trigger`: the
//! adverse fill with both fees, the distance clamped at zero only for a
//! trigger in profit) plus §3.8.3's reserve: the proceeds the charge assumed
//! for a remainder that may instead be written off at zero, never more than G.
//! Latent counts only month K's own cohort (and an entry with no cohort yet);
//! an earlier cohort's leg is carried and its latent is 8p's `CE_lat`.
//!
//! Each leg's latent is one exact rational rounded up once; its unrealized
//! and marked figures are rounded down once. A sum finer than a `Decimal`
//! holds is rounded once more in the same direction, at the finest scale that
//! holds it. Any refusal is no answer, never zero.

use std::cmp::Ordering;

use chrono::{Datelike as _, NaiveDate};
use num_bigint::{BigInt, Sign};
use rust_decimal::Decimal;
use serde::Deserialize;
use thiserror::Error;
use uuid::Uuid;

/// `balance_legs.recovery_state` (v16 §3.3.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryState {
    EntryUnknown,
    OrdersOutstanding,
    Unprotected,
    Unresolved,
    UnresolvedLocked,
    CancelUncertain,
}

/// The leg's quantity partition: Q, C and X.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Partition {
    pub gross: Decimal,
    pub cost: Decimal,
    pub executable: Decimal,
}

/// The current admission's persisted terms (§3.8.2, §3.8.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Terms {
    pub taker_bps: Decimal,
    pub gap_bps: Decimal,
    /// R̂.
    pub remainder_reserve: Decimal,
    /// a.
    pub admission_charge: Decimal,
}

/// One open leg as the ledger holds it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenLeg {
    pub position_id: Uuid,
    pub symbol: String,
    pub cohort_month: Option<NaiveDate>,
    pub recovery_state: Option<RecoveryState>,
    pub partition: Option<Partition>,
    pub consumed: Decimal,
    pub terms: Terms,
    /// The leg's own entry order of its current admission exists and is
    /// terminal (an intent names at most one order).
    pub entry_terminal: bool,
    /// Proven never to have executed (8l-6b's rule, as 8l-6d1 reads it): no
    /// partition, nothing consumed, the current entry terminal, and every
    /// order of the leg terminal with nothing executed and no fill booked.
    pub never_executed: bool,
    pub target_trigger: Decimal,
    /// The trigger of every non-terminal stop of the leg.
    pub stop_triggers: Vec<Decimal>,
}

/// What one leg contributes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegValue {
    pub position_id: Uuid,
    pub symbol: String,
    /// G.
    pub governed: Decimal,
    /// `None` for a carried leg: its latent risk is 8p's `CE_lat`.
    pub latent: Option<Decimal>,
    pub in_flight: bool,
    pub unresolved: bool,
    /// Proven never executed, not in flight and not unresolved: the leg
    /// holds nothing and owes nothing, so the admission path neither
    /// reserves for it nor counts it a duplicate (8l-8a2, DESIGN-r6 §2.4).
    pub holds_nothing: bool,
    /// The acquisition's VWAP, rounded down; `None` before a partition.
    pub entry_price: Option<Decimal>,
    /// The highest live stop trigger, else the admission's target trigger.
    pub stop_price: Decimal,
    pub unrealized: Decimal,
    pub marked: Decimal,
}

/// The open book of the venue for month K.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Valuation {
    /// Σ latent of K's own legs, rounded up.
    pub latent: Decimal,
    /// Σ G × (mark − v) over every open leg, rounded down.
    pub unrealized: Decimal,
    /// Σ G × mark over every open leg, rounded down.
    pub marked_inventory: Decimal,
    pub legs: Vec<LegValue>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ValuationRefusal {
    #[error("leg {0}: {1}")]
    Leg(Uuid, LegRefusal),
    #[error("the mark of {0} is given twice")]
    DuplicateMark(String),
    #[error("{0} does not name a month by its first day")]
    Month(NaiveDate),
    #[error("a total is not representable")]
    Unrepresentable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum LegRefusal {
    #[error("an amount outside the ledger's domain")]
    Invalid,
    #[error("the leg sold more than it owns (deficit)")]
    Deficit,
    #[error("the leg's cohort is after the month")]
    CohortAhead,
    #[error("no positive mark for the leg's symbol")]
    NoMark,
    #[error("the leg's value is not representable")]
    Unrepresentable,
}

/// Values the open legs for month K (`month`, its first day) at `marks`
/// (symbol, price). A mark is needed only for a symbol with G > 0.
pub fn value_open_legs(
    legs: &[OpenLeg],
    month: NaiveDate,
    marks: &[(&str, Decimal)],
) -> Result<Valuation, ValuationRefusal> {
    if month.day() != 1 {
        return Err(ValuationRefusal::Month(month));
    }
    for (index, (symbol, _)) in marks.iter().enumerate() {
        if marks[..index].iter().any(|(other, _)| other == symbol) {
            return Err(ValuationRefusal::DuplicateMark((*symbol).to_string()));
        }
    }
    let values = legs
        .iter()
        .map(|leg| {
            value_leg(leg, month, marks)
                .map_err(|reason| ValuationRefusal::Leg(leg.position_id, reason))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let total = |pick: fn(&LegValue) -> Option<Decimal>, round: Round| {
        let sum = values
            .iter()
            .filter_map(pick)
            .fold(Ratio::zero(), |sum, v| sum.plus(&Ratio::of(v)));
        sum.round(round).ok_or(ValuationRefusal::Unrepresentable)
    };
    Ok(Valuation {
        latent: total(|v| v.latent, Round::Up)?,
        unrealized: total(|v| Some(v.unrealized), Round::Down)?,
        marked_inventory: total(|v| Some(v.marked), Round::Down)?,
        legs: values,
    })
}

fn value_leg(
    leg: &OpenLeg,
    month: NaiveDate,
    marks: &[(&str, Decimal)],
) -> Result<LegValue, LegRefusal> {
    let terms = &leg.terms;
    let bps = |value: Decimal| (Decimal::ZERO..Decimal::from(10_000)).contains(&value);
    let triggers_positive =
        leg.target_trigger > Decimal::ZERO && leg.stop_triggers.iter().all(|t| *t > Decimal::ZERO);
    let partition_valid = leg.partition.is_none_or(|p| {
        !p.gross.is_sign_negative()
            && !p.cost.is_sign_negative()
            && !p.executable.is_sign_negative()
            && p.executable <= p.gross
    });
    if !(bps(terms.taker_bps)
        && bps(terms.gap_bps)
        && !terms.remainder_reserve.is_sign_negative()
        && terms.admission_charge > Decimal::ZERO
        && !leg.consumed.is_sign_negative()
        && triggers_positive
        && partition_valid)
    {
        return Err(LegRefusal::Invalid);
    }
    let executable = leg.partition.map_or(Decimal::ZERO, |p| p.executable);
    if leg.consumed > executable {
        return Err(LegRefusal::Deficit);
    }
    let carried = match leg.cohort_month.map(|cohort| cohort.cmp(&month)) {
        Some(Ordering::Greater) => return Err(LegRefusal::CohortAhead),
        Some(Ordering::Less) => true,
        Some(Ordering::Equal) | None => false,
    };
    let governed = Ratio::of(executable).minus(&Ratio::of(leg.consumed));
    // G is a quantity: exact, never rounded.
    let g = governed.exact().ok_or(LegRefusal::Unrepresentable)?;
    let held = governed.sign() == Sign::Plus;
    let mark = if held {
        let mark = marks.iter().find(|(symbol, _)| *symbol == leg.symbol).map(|(_, mark)| *mark);
        Some(mark.filter(|m| *m > Decimal::ZERO).ok_or(LegRefusal::NoMark)?)
    } else {
        None
    };
    // Not exclusive of `unresolved`: the latent is the largest figure that
    // applies, so no combination of facts lowers it below any of them. A leg
    // proven never to have executed holds nothing and owes nothing (v16
    // §3.5.2: terminal-zero ends the liability), unless its state still
    // says the entry is unknown.
    let in_flight = leg.recovery_state == Some(RecoveryState::EntryUnknown)
        || (!leg.never_executed && (leg.partition.is_none() || !leg.entry_terminal));
    let unresolved = matches!(
        leg.recovery_state,
        Some(RecoveryState::Unresolved | RecoveryState::UnresolvedLocked)
    );
    let (unrealized, marked) = match (leg.partition, mark) {
        (Some(p), Some(mark)) => {
            let mark = Ratio::of(mark);
            let vwap = Ratio::of(p.cost).over(&Ratio::of(p.gross));
            (governed.times(&mark.minus(&vwap)), governed.times(&mark))
        },
        _ => (Ratio::zero(), Ratio::zero()),
    };
    let latent = if carried {
        None
    } else {
        let mut latent = Ratio::zero();
        if let (Some(p), true) = (leg.partition, held) {
            let vwap = Ratio::of(p.cost).over(&Ratio::of(p.gross));
            for trigger in std::iter::once(&leg.target_trigger).chain(&leg.stop_triggers) {
                latent = latent.max(price_at(&governed, &vwap, *trigger, terms));
            }
        }
        if in_flight {
            latent = latent.max(Ratio::of(terms.admission_charge));
        }
        if let (true, Some(mark)) = (unresolved, mark) {
            latent = latent.max(governed.times(&Ratio::of(mark)));
        }
        Some(latent.round(Round::Up).ok_or(LegRefusal::Unrepresentable)?)
    };
    Ok(LegValue {
        position_id: leg.position_id,
        symbol: leg.symbol.clone(),
        governed: g,
        latent,
        in_flight,
        unresolved,
        holds_nothing: leg.never_executed && !in_flight && !unresolved,
        entry_price: match leg.partition {
            Some(p) if p.gross > Decimal::ZERO => Some(
                Ratio::of(p.cost)
                    .over(&Ratio::of(p.gross))
                    .round(Round::Down)
                    .ok_or(LegRefusal::Unrepresentable)?,
            ),
            _ => None,
        },
        stop_price: leg.stop_triggers.iter().copied().max().unwrap_or(leg.target_trigger),
        unrealized: unrealized.round(Round::Down).ok_or(LegRefusal::Unrepresentable)?,
        marked: marked.round(Round::Down).ok_or(LegRefusal::Unrepresentable)?,
    })
}

/// The exact sum of `values` rounded up once (8l-8b's reservation, DESIGN-r6
/// §4.1): never below any sum of the same values rounded part by part.
/// `None` when the sum is not representable.
pub fn sum_rounded_up(values: &[Decimal]) -> Option<Decimal> {
    let mut sum = ExactSum::new();
    for value in values {
        sum.add(*value);
    }
    sum.round_up()
}

/// An exact rational sum of decimal terms and products, rounded once at the
/// end (8l-8b1's reservation: the legs' latents and the pending approvals'
/// stop distance times quantity, none rounded on its own).
#[derive(Debug, Clone)]
pub struct ExactSum(Ratio);

impl Default for ExactSum {
    fn default() -> Self {
        Self::new()
    }
}

impl ExactSum {
    pub fn new() -> Self {
        Self(Ratio::zero())
    }

    pub fn add(&mut self, value: Decimal) {
        self.0 = self.0.plus(&Ratio::of(value));
    }

    /// Adds `a × b`, exactly.
    pub fn add_product(&mut self, a: Decimal, b: Decimal) {
        self.0 = self.0.plus(&Ratio::of(a).times(&Ratio::of(b)));
    }

    /// The sum rounded up once; `None` when not representable.
    pub fn round_up(&self) -> Option<Decimal> {
        self.0.round(Round::Up)
    }
}

/// λ(t) for a held remainder `g` bought at `vwap`.
fn price_at(g: &Ratio, vwap: &Ratio, trigger: Decimal, terms: &Terms) -> Ratio {
    let one = Ratio::of(Decimal::ONE);
    let bps = |value: Decimal| Ratio::of(value).over(&Ratio::of(Decimal::from(10_000)));
    let fee = bps(terms.taker_bps);
    let af = Ratio::of(trigger).times(&one.minus(&bps(terms.gap_bps)));
    let distance = vwap.minus(&af).max(Ratio::zero());
    let fees = fee.times(&vwap.plus(&af));
    let reserve = g.min(Ratio::of(terms.remainder_reserve));
    g.times(&distance.plus(&fees)).plus(&reserve.times(&af).times(&one.minus(&fee)))
}

#[derive(Debug, Clone, Copy)]
enum Round {
    Up,
    Down,
}

/// An exact rational n / d, d > 0; never reduced (the values are few and
/// bounded).
#[derive(Debug, Clone)]
struct Ratio {
    n: BigInt,
    d: BigInt,
}

impl Ratio {
    fn zero() -> Self {
        Self { n: BigInt::ZERO, d: BigInt::from(1) }
    }

    fn of(value: Decimal) -> Self {
        Self {
            n: BigInt::from(value.mantissa()),
            d: pow10(value.scale()),
        }
    }

    fn sign(&self) -> Sign {
        self.n.sign()
    }

    fn plus(&self, other: &Self) -> Self {
        Self {
            n: &self.n * &other.d + &other.n * &self.d,
            d: &self.d * &other.d,
        }
    }

    fn minus(&self, other: &Self) -> Self {
        self.plus(&Self { n: -&other.n, d: other.d.clone() })
    }

    fn times(&self, other: &Self) -> Self {
        Self {
            n: &self.n * &other.n,
            d: &self.d * &other.d,
        }
    }

    /// `self / other`, other > 0 (a divisor of zero is never asked for: a
    /// VWAP is divided only for a held remainder, whose Q is positive).
    fn over(&self, other: &Self) -> Self {
        debug_assert!(other.sign() == Sign::Plus);
        Self {
            n: &self.n * &other.d,
            d: &self.d * &other.n,
        }
    }

    fn compare(&self, other: &Self) -> Ordering {
        (&self.n * &other.d).cmp(&(&other.n * &self.d))
    }

    fn max(self, other: Self) -> Self {
        if other.compare(&self) == Ordering::Greater {
            other
        } else {
            self
        }
    }

    fn min(&self, other: Self) -> Self {
        if other.compare(self) == Ordering::Less {
            other
        } else {
            self.clone()
        }
    }

    /// This value as a `Decimal`, only when one holds it exactly.
    fn exact(&self) -> Option<Decimal> {
        let value = self.round(Round::Down)?;
        (Ratio::of(value).compare(self) == Ordering::Equal).then_some(value)
    }

    /// The nearest `Decimal` in the direction `round`, at the finest scale
    /// whose coefficient fits; exact whenever a `Decimal` holds the value.
    fn round(&self, round: Round) -> Option<Decimal> {
        (0..=Decimal::MAX_SCALE).rev().find_map(|scale| {
            let scaled = &self.n * pow10(scale);
            // BigInt division truncates toward zero.
            let mut quotient = &scaled / &self.d;
            if &quotient * &self.d != scaled {
                match (round, scaled.sign()) {
                    (Round::Down, Sign::Minus) => quotient -= 1,
                    (Round::Up, Sign::Plus) => quotient += 1,
                    _ => {},
                }
            }
            let coefficient = i128::try_from(&quotient).ok()?;
            Decimal::try_from_i128_with_scale(coefficient, scale).ok()
        })
    }
}

fn pow10(exponent: u32) -> BigInt {
    BigInt::from(10_u8).pow(exponent)
}

#[cfg(test)]
mod tests;

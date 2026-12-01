//! Canonical realized net of a Spot leg in one month (ADR-0056 8l-6, v16
//! §3.7.2): the events E1–E4 of the leg dated in the month, in exact decimal
//! arithmetic. Inert: no reader, writer or admission consumes it yet.
//!
//! With VWAP = C / Q and D = Q − B − X, B read only final:
//!
//! | Event   | Amount                       | Dated                         |
//! |---------|------------------------------|-------------------------------|
//! | E1 + E2 | −(Q − X) × VWAP              | the entry's last fill         |
//! | E3_j    | q_j × (p_j − VWAP) − fee_j   | the sell fill                 |
//! | E4      | −R × VWAP                    | the close                     |
//!
//! The month's sum is Σ_M (q_j p_j − fee_j) − k × C / Q with the coefficient
//! k = [Q − X] + Σ_M q_j + [R], each bracket counted when its event is dated
//! in the month. It is realized only: the principal of unsold inventory is
//! never charged. The one division per leg-month rounds toward the larger
//! charge; when k = Q (the leg's whole life in the month) the charge is
//! exactly C and no division happens.

use std::{cmp::Ordering, ops::Range};

use chrono::{DateTime, Utc};
use num_bigint::{BigInt, Sign};
use rust_decimal::Decimal;
use thiserror::Error;

use crate::{boundary_carry::Fill, venue_ledger::LegPartition};

/// The economic facts of one leg, complete as the ledger holds them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegEconomics<'a> {
    pub partition: Option<LegPartition>,
    /// The venue time of the entry's last fill: the date of E1 + E2.
    pub entry_filled_at: DateTime<Utc>,
    /// Every sell and stop fill of the leg; `commission` is the quote fee.
    pub sells: &'a [Fill],
    pub close: Option<LegClose>,
}

/// The leg's close: its date and the written-off remainder R.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegClose {
    pub at: DateTime<Utc>,
    pub write_off: Decimal,
}

/// Why a leg has no canonical net: never read as zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum NetRefusal {
    #[error("the leg has no recorded entry partition")]
    NoPartition,
    #[error("the entry's base commission is still provisional")]
    ProvisionalFee,
    #[error("an amount is outside the ledger's domain")]
    Invalid,
    #[error("the leg sold or wrote off more than it executed")]
    Deficit,
    #[error("the close does not account for the executable quantity")]
    InconsistentClose,
    #[error("the net is not representable as a decimal")]
    Overflow,
}

/// Σ E1–E4 of `leg` dated in `month` (half-open), rounded once toward the
/// larger charge.
pub fn leg_month_net(
    leg: &LegEconomics<'_>,
    month: &Range<DateTime<Utc>>,
) -> Result<Decimal, NetRefusal> {
    let LegPartition {
        gross,
        cost,
        base_fee,
        base_fee_final,
        executable,
    } = leg.partition.ok_or(NetRefusal::NoPartition)?;
    if !base_fee_final {
        return Err(NetRefusal::ProvisionalFee);
    }
    let (q, c, x) = (Exact::of(gross), Exact::of(cost), Exact::of(executable));
    let dust = q.minus(&Exact::of(base_fee)).minus(&x);
    let positive = q.sign() == Sign::Plus && c.sign() == Sign::Plus;
    if !positive
        || base_fee.is_sign_negative()
        || x.sign() == Sign::Minus
        || dust.sign() == Sign::Minus
    {
        return Err(NetRefusal::Invalid);
    }
    let valid = |f: &Fill| {
        f.qty > Decimal::ZERO && f.price > Decimal::ZERO && f.commission >= Decimal::ZERO
    };
    if !leg.sells.iter().all(valid) {
        return Err(NetRefusal::Invalid);
    }
    let sold = Exact::sum(leg.sells.iter().map(|f| Exact::of(f.qty)));
    let write_off = match leg.close {
        Some(close) if close.write_off.is_sign_negative() => return Err(NetRefusal::Invalid),
        Some(close) => Exact::of(close.write_off),
        None => Exact::zero(),
    };
    match (sold.plus(&write_off).compare(&x), leg.close) {
        (Ordering::Greater, _) => return Err(NetRefusal::Deficit),
        (Ordering::Less, Some(_)) => return Err(NetRefusal::InconsistentClose),
        _ => {},
    }

    let mut coefficient = Exact::zero();
    if month.contains(&leg.entry_filled_at) {
        coefficient = q.minus(&x);
    }
    let mut cash = Exact::zero();
    for fill in leg.sells.iter().filter(|f| month.contains(&f.trade_time)) {
        coefficient = coefficient.plus(&Exact::of(fill.qty));
        let proceeds = Exact::of(fill.qty).times(&Exact::of(fill.price));
        cash = cash.plus(&proceeds.minus(&Exact::of(fill.commission)));
    }
    if let Some(close) = leg.close.filter(|close| month.contains(&close.at)) {
        coefficient = coefficient.plus(&Exact::of(close.write_off));
    }
    if coefficient.compare(&q) == Ordering::Equal {
        return cash.minus(&c).to_decimal();
    }
    // cash − k × C / Q as one fraction over Q's coefficient, floored once.
    let scale = cash.scale.max(coefficient.scale + c.scale);
    let numerator = cash.at(scale) * &q.n - coefficient.times(&c).at(scale) * pow10(q.scale);
    floor_to_decimal(&numerator, &(&q.n * pow10(scale)))
}

/// The cohort's realized net of `month` (v16 C7): Σ [`leg_month_net`] over
/// the legs of cohort M, each floored once, summed exactly. A sum finer than a
/// `Decimal` holds is floored to the finest scale that holds it, toward the
/// lower net (the larger charge), by less than one unit of that scale; one
/// that does not fit at all refuses. The first leg without a net refuses the
/// whole month, by its index.
pub fn cohort_month_net<'a>(
    legs: impl IntoIterator<Item = &'a LegEconomics<'a>>,
    month: &Range<DateTime<Utc>>,
) -> Result<Decimal, CohortRefusal> {
    let mut total = Exact::zero();
    for (index, leg) in legs.into_iter().enumerate() {
        let net =
            leg_month_net(leg, month).map_err(|refusal| CohortRefusal::Leg(index, refusal))?;
        total = total.plus(&Exact::of(net));
    }
    total.to_decimal().map_err(|_| CohortRefusal::Overflow)
}

/// Why a cohort month has no net: never read as zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CohortRefusal {
    #[error("leg {0}: {1}")]
    Leg(usize, NetRefusal),
    #[error("the cohort's net is not representable as a decimal")]
    Overflow,
}

/// `n / 10^scale`, exact and signed.
#[derive(Debug, Clone)]
struct Exact {
    n: BigInt,
    scale: u32,
}

impl Exact {
    fn of(value: Decimal) -> Self {
        Self {
            n: BigInt::from(value.mantissa()),
            scale: value.scale(),
        }
    }

    fn zero() -> Self {
        Self { n: BigInt::ZERO, scale: 0 }
    }

    fn sum(values: impl Iterator<Item = Self>) -> Self {
        values.fold(Self::zero(), |total, value| total.plus(&value))
    }

    fn sign(&self) -> Sign {
        self.n.sign()
    }

    fn at(&self, scale: u32) -> BigInt {
        &self.n * pow10(scale - self.scale)
    }

    fn plus(&self, other: &Self) -> Self {
        let scale = self.scale.max(other.scale);
        Self {
            n: self.at(scale) + other.at(scale),
            scale,
        }
    }

    fn minus(&self, other: &Self) -> Self {
        let negated = Self { n: -&other.n, scale: other.scale };
        self.plus(&negated)
    }

    fn times(&self, other: &Self) -> Self {
        Self {
            n: &self.n * &other.n,
            scale: self.scale + other.scale,
        }
    }

    fn compare(&self, other: &Self) -> Ordering {
        let scale = self.scale.max(other.scale);
        self.at(scale).cmp(&other.at(scale))
    }

    fn to_decimal(&self) -> Result<Decimal, NetRefusal> {
        floor_to_decimal(&self.n, &pow10(self.scale))
    }
}

/// The largest `Decimal` not above `numerator / denominator` (denominator >
/// 0), at the finest scale whose coefficient fits; exact whenever a
/// `Decimal` holds the value.
fn floor_to_decimal(numerator: &BigInt, denominator: &BigInt) -> Result<Decimal, NetRefusal> {
    (0..=Decimal::MAX_SCALE)
        .rev()
        .find_map(|scale| {
            let scaled = numerator * pow10(scale);
            // BigInt division truncates toward zero: a negative inexact
            // quotient, zero included, moves down by one.
            let mut floor = &scaled / denominator;
            if scaled.sign() == Sign::Minus && &floor * denominator != scaled {
                floor -= 1;
            }
            let coefficient = i128::try_from(&floor).ok()?;
            Decimal::try_from_i128_with_scale(coefficient, scale).ok()
        })
        .ok_or(NetRefusal::Overflow)
}

fn pow10(exponent: u32) -> BigInt {
    BigInt::from(10_u8).pow(exponent)
}

#[cfg(test)]
mod tests;

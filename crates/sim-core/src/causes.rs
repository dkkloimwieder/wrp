//! Reasons why an item cost more or less than its standard cost.
//!
//! For a job with S started units, G good units and the planned yield Y, Cu
//! is the cost of the source used and Cp the cost of the preferred source:
//!
//! ```text
//! lot size   = setup cost used - S * setup cost of one unit in a standard lot
//! run time   = run cost used - S * run cost of one unit at the rate
//! material   = (parts used - S * parts including component loss) * standard cost of the parts
//! scrap      = (S * Y - G) * Cu
//! source     = G * (Cu - Cp)
//! parts cost = cost of the parts used - their standard cost
//! ```
//!
//! If units are lost before the last operation, the later operations work on fewer units
//! and take fewer parts. The first three count this work and these parts as used, and the
//! scrap is lower by the same amount. So an early loss costs less than a late one, and the
//! other differences do not show a false saving.
//!
//! The first five explain the job cost with parts at standard minus G * Cp.
//! All six explain the cost of the job minus G * Cp. A quotient such as
//! 1 / 0.95 has no end, so both sums can differ in the last of 28 digits.

use rust_decimal::Decimal;

use crate::SimError;
use crate::basis::{MakeBasis, SourceBasis, minus, plus, times};

/// Differences from the standard cost. A positive number is a higher cost.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Causes {
    /// Setup of a lot that differs from the standard lot.
    pub lot_size: Decimal,
    /// Run time above or below the rate of the operation.
    pub run_time: Decimal,
    /// Quantity of parts used.
    pub material: Decimal,
    /// Good units above or below the planned yield, without the work and the parts that the
    /// lost units did not need any more.
    pub scrap: Decimal,
    /// Use of a source that is not the preferred one.
    pub source: Decimal,
    /// Parts that cost more or less than their standard. It repeats lower levels.
    pub parts_cost: Decimal,
}

impl Causes {
    /// Adds the differences of another job, receipt or trial.
    pub(crate) fn add(&mut self, other: &Self) -> Result<(), SimError> {
        for (sum, value) in [
            (&mut self.lot_size, other.lot_size),
            (&mut self.run_time, other.run_time),
            (&mut self.material, other.material),
            (&mut self.scrap, other.scrap),
            (&mut self.source, other.source),
            (&mut self.parts_cost, other.parts_cost),
        ] {
            *sum = plus(*sum, value)?;
        }
        Ok(())
    }
}

/// What a job used.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct JobCost {
    pub(crate) setup: Decimal,
    pub(crate) run: Decimal,
    /// Parts at their average cost when the job took them.
    pub(crate) parts: Decimal,
    /// The same parts at standard cost, not rounded.
    pub(crate) parts_at_standard: Decimal,
}

impl JobCost {
    /// Returns the cost that the good units share.
    pub(crate) fn total(&self) -> Result<Decimal, SimError> {
        plus(plus(self.setup, self.run)?, self.parts)
    }

    /// Returns the cost without the differences of lower levels.
    pub(crate) fn at_standard(&self) -> Result<Decimal, SimError> {
        plus(plus(self.setup, self.run)?, self.parts_at_standard)
    }
}

/// Work and parts at standard cost that a job did not need, because units were lost before.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Saved {
    pub(crate) setup: Decimal,
    pub(crate) run: Decimal,
    pub(crate) parts: Decimal,
}

impl Saved {
    fn total(&self) -> Result<Decimal, SimError> {
        plus(plus(self.setup, self.run)?, self.parts)
    }
}

/// Explains the cost of a completed job, also without any good unit.
pub(crate) fn of_job(
    (source, make): (&SourceBasis, &MakeBasis),
    preferred: Decimal,
    started: Decimal,
    good: Decimal,
    job: &JobCost,
    saved: &Saved,
) -> Result<Causes, SimError> {
    let planned_good = times(started, make.yield_rate)?;
    let lost = times(minus(planned_good, good)?, source.cost)?;
    Ok(Causes {
        lot_size: plus(minus(job.setup, times(started, make.setup)?)?, saved.setup)?,
        run_time: plus(minus(job.run, times(started, make.run)?)?, saved.run)?,
        // MRP rounds the planned quantity. The standard cost does not.
        material: plus(
            minus(job.parts_at_standard, times(started, make.parts)?)?,
            saved.parts,
        )?,
        scrap: minus(lost, saved.total()?)?,
        source: times(good, minus(source.cost, preferred)?)?,
        parts_cost: minus(job.parts, job.parts_at_standard)?,
    })
}

/// Explains the value of bought or transferred units.
///
/// The cost is that of one unit from the source used.
pub(crate) fn of_receipt(
    cost: Decimal,
    preferred: Decimal,
    units: Decimal,
    value: Decimal,
) -> Result<Causes, SimError> {
    Ok(Causes {
        source: times(units, minus(cost, preferred)?)?,
        parts_cost: minus(value, times(units, cost)?)?,
        ..Causes::default()
    })
}

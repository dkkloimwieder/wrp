//! Work still to do from the posted facts of a job.

use crate::{PlanError, qty};
use rust_decimal::Decimal;

/// Base units and copied settings of an operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Posting {
    /// Copied percentage.
    pub yield_pct: Decimal,
    /// Completed execution units.
    pub completed: Decimal,
    /// Actual loss at this operation.
    pub scrap: Decimal,
    /// No further work or planned loss.
    pub finished: bool,
    /// Explicit operation quantity, if present.
    pub target: Option<Decimal>,
}

/// Stored job quantities in base units.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Facts {
    /// Original start.
    pub started: Decimal,
    /// Maximum delivery including receipts.
    pub promised: Decimal,
    /// Good units received.
    pub built: Decimal,
    /// Base units per order unit.
    pub rate: Decimal,
    /// Receipts require whole units.
    pub whole: bool,
    /// Operations in route order.
    pub steps: Vec<Posting>,
}

/// Quantities at one operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    /// Input before posted work and builds.
    pub input: Decimal,
    /// Job units reaching the operation, independent of its work target.
    pub material_input: Decimal,
    /// Physical delivery after builds at the final operation, including surplus.
    pub receipt: Option<Decimal>,
    /// Loss still expected on units in work.
    pub loss: Decimal,
    /// Input of the original booking, before any posted loss.
    pub planned: Decimal,
    /// Expected output before builds.
    pub output: Decimal,
    /// Input for the outstanding share of the job.
    pub units: Decimal,
    /// Work completed on the outstanding share.
    pub done: Decimal,
    /// Work outstanding.
    pub open: Decimal,
}

/// Forward forecast for a single order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Work {
    /// Good units still due.
    pub good: Decimal,
    /// Operations in route order.
    pub steps: Vec<Step>,
}

impl Facts {
    /// Start with the original quantity. Round the cumulative percentage half up
    /// to six places after each operation. Posted loss and completed work bound the loss.
    /// When either bound changes output it resets the product basis.
    /// Round receipts down to whole units or up to six places in base units.
    /// Divide the remaining planned loss in proportion to the outstanding
    /// delivery. Receipt rounding changes no operation loss. A smaller
    /// promise limits planning only. At completion receive the full balance.
    /// For each input independently truncate the built share to six places
    /// in order units. Never propagate that rounding into another operation.
    ///
    /// # Errors
    ///
    /// Returns an error if a receipt or a posted quantity is out of range.
    pub fn forecast(&self) -> Result<Work, PlanError> {
        let mut later = self.steps.iter().map(|s| s.scrap).sum::<Decimal>();
        let path = self.steps.iter().map(|s| {
            (
                if s.finished {
                    Decimal::ONE_HUNDRED
                } else {
                    s.yield_pct
                },
                s.scrap,
                s.completed,
            )
        });
        let route: Vec<_> = qty::operation_units(self.started, path).collect();
        let physical = qty::good_output(
            *route.last().unwrap_or(&self.started),
            Decimal::ONE,
            Decimal::ONE,
            self.whole,
        )?;
        let delivery = physical.min(self.promised);
        let mut steps = Vec::with_capacity(self.steps.len());
        let mut prefix = Decimal::ONE_HUNDRED;

        for (i, s) in self.steps.iter().enumerate() {
            let input = route[i];
            let available = qty::in_work(input, later);
            later -= s.scrap;
            let output = route[i + 1];
            let target = s.target.unwrap_or(self.started);
            let built = if delivery.is_zero() {
                self.built
            } else {
                (self.built * available / delivery / self.rate).trunc_with_scale(6) * self.rate
            };
            let units = qty::in_work(available, built);
            let full = qty::in_work(target, self.started - input);
            let open = if s.finished {
                Decimal::ZERO
            } else {
                qty::in_work(full, s.completed.max(built + later + s.scrap))
            };
            let done = if s.finished {
                units
            } else {
                qty::in_work(s.completed, built + later + s.scrap).min(units)
            };
            steps.push(Step {
                input: full,
                material_input: input,
                receipt: (i + 1 == self.steps.len()).then(|| qty::in_work(physical, self.built)),
                loss: if s.finished || s.yield_pct == Decimal::ONE_HUNDRED {
                    Decimal::ZERO
                } else {
                    let loss = qty::in_work(available, qty::in_work(output, later));
                    if delivery > self.built {
                        loss * (delivery - self.built) / delivery
                    } else {
                        loss
                    }
                },
                planned: qty::at_operation(target, prefix),
                output,
                units,
                done,
                open,
            });
            prefix = qty::combined_yield(prefix, s.yield_pct);
            if prefix.is_zero() {
                return Err(crate::error::invalid_snapshot(
                    "cumulative operation yield rounds to zero at step",
                    i + 1,
                ));
            }
        }
        Ok(Work {
            good: qty::in_work(delivery, self.built),
            steps,
        })
    }
}

/// Stored component quantities in base units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Part {
    /// Net total before the component loss.
    pub expected: Decimal,
    /// Material already issued.
    pub used: Decimal,
    /// Exact amount per base unit started.
    pub ratio: Option<(Decimal, Decimal)>,
    /// Base units of the component per order unit and the order conversion.
    pub per_unit: Option<(Decimal, Decimal)>,
    /// Base units per component line unit.
    pub line_rate: Decimal,
    /// Copied component percentage.
    pub pct: Decimal,
    /// Rounding of this component.
    pub whole: bool,
}
impl Part {
    fn round(&self, n: Decimal) -> Decimal {
        if self.whole {
            n.ceil()
        } else {
            n.round_dp_with_strategy(6, rust_decimal::RoundingStrategy::MidpointAwayFromZero)
        }
    }
    /// Keep the copied ratio until a manual total replaces it.
    pub fn factors(&self, start: Decimal) -> (Decimal, Decimal) {
        self.ratio
            .filter(|&(n, d)| {
                self.round(start * n / (d * self.line_rate)) * self.line_rate == self.expected
            })
            .or_else(|| {
                self.per_unit
                    .filter(|&(n, d)| self.round(start * n / d) == self.expected)
            })
            .unwrap_or((self.expected, start))
    }
    /// Full requirement before issues.
    pub fn gross(&self, start: Decimal, input: Decimal) -> Decimal {
        Self {
            used: Decimal::ZERO,
            ..*self
        }
        .balance(start, input)
    }
    /// Subtract issues before the only rounding of the remaining need.
    pub fn balance(&self, start: Decimal, input: Decimal) -> Decimal {
        if input == start
            && self.pct == Decimal::ONE_HUNDRED
            && !self.ratio.is_some_and(|r| self.factors(start) == r)
        {
            return self.round(qty::in_work(self.expected, self.used));
        }
        // Without a start quantity a manual total still applies in full.
        let (input, n, d) = if start.is_zero() {
            (Decimal::ONE, self.expected, Decimal::ONE)
        } else {
            let (n, d) = self.factors(start);
            (input, n, d)
        };
        let divisor = d * self.pct;
        self.round(
            (input * n * Decimal::ONE_HUNDRED - self.used * divisor).max(Decimal::ZERO) / divisor,
        )
    }
}

//! Dated pool balances.
use super::{BTreeMap, CombineStart, Decimal, NaiveDate, PlanError, add, sub};
use crate::TriggerType;
#[cfg(test)]
mod tests;

#[derive(Default, Clone, Copy)]
pub(super) struct Day {
    pub need: Decimal,
    pub supply: Decimal,
    expired: Decimal,
    missing: Decimal,
}

pub(super) struct Input {
    today: NaiveDate,
    window: i64,
    anchor: CombineStart,
    pub days: BTreeMap<NaiveDate, Day>,
    /// Units by the day on which the scheduled work takes them.
    pub uses: BTreeMap<NaiveDate, Decimal>,
    pub stock: Decimal,
    pub expiry: BTreeMap<NaiveDate, Decimal>,
    pub safety: Decimal,
    pub rework: Decimal,
    pub trace: Option<String>,
}

/// An increase in the cumulative shortage within one grouping window.
#[derive(Debug, Clone, Copy)]
pub(in crate::net) struct Peak {
    pub date: NaiveDate,
    pub units: Decimal,
}

#[derive(Debug)]
pub(super) struct Lot {
    pub due: NaiveDate,
    pub units: Decimal,
    pub trigger: TriggerType,
    pub group: NaiveDate,
}

impl Input {
    pub fn new(today: NaiveDate, window: i64, anchor: CombineStart) -> Self {
        Self {
            trace: None,
            today,
            window,
            anchor,
            days: BTreeMap::new(),
            uses: BTreeMap::new(),
            stock: Decimal::ZERO,
            expiry: BTreeMap::new(),
            safety: Decimal::ZERO,
            rework: Decimal::ZERO,
        }
    }

    // Consume the earliest expiry first. Only actual needs count here.
    fn prepare(&mut self) -> Result<Decimal, PlanError> {
        let mut stock = self.stock;
        let mut eligible = Decimal::ZERO;
        let mut uses = self.uses.iter().peekable();
        for (&last, &q) in &self.expiry {
            while let Some((_, &units)) = uses.next_if(|&(date, _)| *date <= last) {
                eligible = add(eligible, units)?;
            }
            let used = q.min(eligible);
            eligible = sub(eligible, used)?;
            stock = add(stock, q)?;
            if let Some(date) = last.succ_opt() {
                self.days.entry(date).or_default().expired = sub(q, used)?;
            }
        }
        let balance = sub(stock, self.safety)?;
        self.days.entry(self.today).or_default().missing = (-balance).max(Decimal::ZERO);
        Ok(balance.max(Decimal::ZERO))
    }

    fn trigger(&self, balance: Decimal) -> TriggerType {
        if balance < Decimal::ZERO && balance >= -self.safety {
            TriggerType::SafetyStockRefill
        } else {
            TriggerType::MrpShortage
        }
    }

    fn together(&self, a: NaiveDate, b: NaiveDate) -> bool {
        if self.window == 0 || a < self.today {
            return false;
        }
        match self.anchor {
            CombineStart::FirstNeed => (b - a).num_days() < self.window,
            CombineStart::Fixed => {
                let block = |d: NaiveDate| {
                    ((d - chrono::DateTime::UNIX_EPOCH.date_naive()).num_days() - 4)
                        .div_euclid(self.window)
                };
                block(a) == block(b)
            }
        }
    }

    pub fn run<S, T, F: Fn(NaiveDate) -> bool>(
        &mut self,
        state: &mut S,
        group: impl Fn(&S, Peak, TriggerType) -> Result<(F, Option<T>), PlanError>,
        mut size: impl FnMut(&mut S, &[Peak], TriggerType, Option<T>) -> Result<Vec<Decimal>, PlanError>,
    ) -> Result<Vec<Lot>, PlanError> {
        let mut balance = self.prepare()?;
        let mut lots = Vec::new();
        let mut forced = self.rework;
        for (&date, d) in &self.days {
            let before = balance;
            balance = sub(add(balance, d.supply)?, add(d.expired, d.missing)?)?;
            let refill = (!d.missing.is_zero() || (!d.expired.is_zero() && d.need.is_zero()))
                && balance < Decimal::ZERO;
            let mut made = Decimal::ZERO;
            for floor in [true, false] {
                if floor && !refill {
                    continue;
                }
                if !floor {
                    balance = sub(balance, d.need)?;
                    if d.need.is_zero() {
                        continue;
                    }
                }
                let mut short = (-balance).max(if floor { Decimal::ZERO } else { forced });
                if short.is_zero() {
                    continue;
                }
                let first_trigger = self.trigger(balance);
                let mut trigger = first_trigger;
                let mut peaks = vec![Peak { date, units: short }];
                let mut future = balance;
                let mut window = None;
                if !floor {
                    use std::ops::Bound::{Excluded, Unbounded};
                    for (&next, row) in self.days.range((Excluded(date), Unbounded)) {
                        if !self.together(date, next) || !row.missing.is_zero() {
                            break;
                        }
                        let (valid, _) = match &window {
                            Some(pair) => pair,
                            None => window.insert(group(state, peaks[0], trigger)?),
                        };
                        if !valid(next) {
                            break;
                        }
                        future = sub(add(future, row.supply)?, add(row.need, row.expired)?)?;
                        let gap = -future;
                        if row.need > Decimal::ZERO && gap > short {
                            trigger = self.trigger(future);
                            short = gap;
                            peaks.push(Peak {
                                date: next,
                                units: short,
                            });
                        }
                    }
                }
                let last = peaks[peaks.len() - 1].date;
                let mut covered = Decimal::ZERO;
                let mut pending = peaks.iter().peekable();
                // A later shortage can change the trigger even on a one-day retry.
                let first = window
                    .and_then(|(_, first)| first)
                    .filter(|_| trigger == first_trigger);
                for units in size(state, &peaks, trigger, first)? {
                    while pending.next_if(|p| p.units <= covered).is_some() {}
                    let due = pending.peek().map_or(last, |p| p.date);
                    lots.push(Lot {
                        due,
                        units,
                        trigger,
                        group: date,
                    });
                    covered = add(covered, units)?;
                }
                if covered < peaks[0].units {
                    return Err(crate::error::internal_invariant(
                        "lot sizes must cover the shortage",
                    ));
                }
                balance = add(balance, covered)?;
                made = add(made, covered)?;
                forced = sub(forced, covered)?.max(Decimal::ZERO);
            }
            if let Some(text) = &mut self.trace {
                use std::fmt::Write;
                let _ = writeln!(
                    text,
                    "{date} {} {} {before} {made} {balance}",
                    d.need, d.supply
                );
            }
        }
        Ok(lots)
    }
}

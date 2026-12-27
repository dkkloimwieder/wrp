//! Pool balances. Neither order identity nor scheduled arrival enters this calculation.
use super::{BTreeMap, CombineStart, Decimal, NaiveDate, PlanError, TriggerType, add, sub};
#[cfg(test)]
mod tests;

#[derive(Default, Clone, Copy)]
pub(super) struct Day {
    pub need: Decimal,
    pub members: usize,
    pub supply: Decimal,
    pub open: Decimal,
    expired: Decimal,
    missing: Decimal,
}

pub(super) struct Input {
    today: NaiveDate,
    window: i64,
    anchor: CombineStart,
    pub days: BTreeMap<NaiveDate, Day>,
    pub stock: Decimal,
    pub tolerance: u32,
    pub expiry: BTreeMap<NaiveDate, Decimal>,
    pub safety: Decimal,
    pub rework: Decimal,
    pub cutoff: Option<NaiveDate>,
    pub trace: Option<String>,
}

/// An increase in the cumulative shortage within one grouping window.
#[derive(Debug, Clone, Copy)]
pub(in crate::net) struct Peak {
    pub date: NaiveDate,
    /// Target after late receipts and the limit on new units.
    pub units: Decimal,
    /// Gap before those reductions, used to trial the first receipt.
    pub gap: Decimal,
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
            cutoff: None,
            trace: None,
            tolerance: 5,
            today,
            window,
            anchor,
            days: BTreeMap::new(),
            stock: Decimal::ZERO,
            expiry: BTreeMap::new(),
            safety: Decimal::ZERO,
            rework: Decimal::ZERO,
        }
    }

    // Consume the earliest expiry first. Only actual needs count here.
    fn prepare(&mut self) -> Result<(Decimal, Decimal), PlanError> {
        let mut stock = self.stock;
        let mut allowed = sub(self.safety, stock)?;
        for d in self.days.values() {
            allowed = sub(add(allowed, d.need)?, d.supply)?;
        }
        let mut eligible = Decimal::ZERO;
        let mut needs = self.days.clone().into_iter().peekable();
        for (&last, &q) in &self.expiry {
            while let Some((_, day)) = needs.next_if(|(date, _)| *date <= last) {
                eligible = add(eligible, day.need)?;
            }
            let used = q.min(eligible);
            eligible = sub(eligible, used)?;
            stock = add(stock, q)?;
            allowed = sub(allowed, used)?;
            if let Some(date) = last.succ_opt() {
                self.days.entry(date).or_default().expired = sub(q, used)?;
            }
        }
        let balance = sub(stock, self.safety)?;
        self.days.entry(self.today).or_default().missing = (-balance).max(Decimal::ZERO);
        Ok((balance.max(Decimal::ZERO), allowed.max(self.rework)))
    }

    fn trigger(&self, balance: Decimal) -> TriggerType {
        if balance < Decimal::ZERO && balance >= -self.safety {
            TriggerType::SafetyStockRefill
        } else {
            TriggerType::MrpShortage
        }
    }

    fn shortage(
        &self,
        date: NaiveDate,
        balance: Decimal,
        cutoff: &mut Option<NaiveDate>,
        arrival: &impl Fn(NaiveDate, Decimal, TriggerType) -> Option<NaiveDate>,
    ) -> Result<Decimal, PlanError> {
        use std::ops::Bound::Excluded;
        let end = date
            .checked_add_days(chrono::Days::new(self.tolerance.into()))
            .unwrap_or(NaiveDate::MAX);
        let mut short = (-balance).max(Decimal::ZERO);
        if short.is_zero() {
            return Ok(short);
        }
        // A probe needs the full window even when the first receipt
        // covers the gap. Surplus can restore the floor.
        let limit = std::cell::LazyCell::new(|| {
            end.max(arrival(date, -balance, self.trigger(balance)).unwrap_or(end))
        });
        if let Some(last) = cutoff {
            *last = (*last).max(*limit);
        }
        for (&due, day) in self
            .days
            .range((Excluded(date), std::ops::Bound::Unbounded))
        {
            if short.is_zero() || (due > end && due > *limit) {
                break;
            }
            short = sub(short, day.open)?.max(Decimal::ZERO);
        }
        Ok(short)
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

    pub fn run(
        &mut self,
        arrival: impl Fn(NaiveDate, Decimal, TriggerType) -> Option<NaiveDate>,
        common: impl Fn(NaiveDate, NaiveDate) -> bool,
        mut size: impl FnMut(&[Peak], usize, TriggerType) -> Result<Vec<Decimal>, PlanError>,
    ) -> Result<Vec<Lot>, PlanError> {
        let (mut balance, mut allowed) = self.prepare()?;
        let mut cutoff = self.cutoff;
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
                let mut short = self
                    .shortage(date, balance, &mut cutoff, &arrival)?
                    .max(if floor { Decimal::ZERO } else { forced })
                    .min(allowed);
                if short.is_zero() {
                    continue;
                }
                let mut trigger = self.trigger(balance);
                let mut peaks = vec![Peak {
                    date,
                    units: short,
                    gap: -balance,
                }];
                let mut future = balance;
                if !floor {
                    use std::ops::Bound::{Excluded, Unbounded};
                    for (&next, row) in self.days.range((Excluded(date), Unbounded)) {
                        if short == allowed
                            || !self.together(date, next)
                            || !row.missing.is_zero()
                            || !common(date, next)
                        {
                            break;
                        }
                        future = sub(add(future, row.supply)?, add(row.need, row.expired)?)?;
                        let gap = self.shortage(next, future, &mut cutoff, &arrival)?;
                        if row.need > Decimal::ZERO && gap > short {
                            trigger = self.trigger(future);
                            short = gap.min(allowed);
                            peaks.push(Peak {
                                date: next,
                                units: short,
                                gap: -future,
                            });
                        }
                    }
                }
                let last = peaks[peaks.len() - 1].date;
                let mut covered = Decimal::ZERO;
                for units in size(&peaks, d.members, trigger)? {
                    let due = peaks
                        .iter()
                        .find(|p| p.units > covered)
                        .map_or(last, |p| p.date);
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
                allowed = sub(allowed, covered)?.max(Decimal::ZERO);
                forced = sub(forced, covered)?.max(Decimal::ZERO);
            }
            if let Some(text) = &mut self.trace {
                use std::fmt::Write;
                let _ = writeln!(
                    text,
                    "{date} {} {} {before} {made} {allowed} {balance}",
                    d.need, d.supply
                );
            }
        }
        self.cutoff = cutoff;
        Ok(lots)
    }
}

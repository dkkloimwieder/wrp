//! The load of the work centers from an average need.
//!
//! The load is the run time and the setup time of all lots, divided by the normal open hours
//! of all stations. Closures of the calendars, the stock and the policies do not count. Each
//! item uses its preferred source only.
//!
//! The number of lots comes from the periods whose needs share one order. MRP decides it in
//! the same way, but with the values of the policy.

use std::collections::{BTreeMap, BTreeSet};

use mrp_core::NodeKey;
use rust_decimal::{Decimal, RoundingStrategy};
use sim_core::SimError;
use sim_core::demand::Need;

use super::DemandFault;
use super::factory::Factory;

const SECONDS_PER_HOUR: Decimal = Decimal::from_parts(3600, 0, 0, false, 0);
const DAYS_PER_WEEK: u32 = 7;

fn in_range(value: Option<Decimal>) -> Result<Decimal, DemandFault> {
    value.ok_or(DemandFault::OutOfRange)
}

// The paths of a valid catalog fail only if a quantity is too large.
pub(super) fn too_large(_: SimError) -> DemandFault {
    DemandFault::OutOfRange
}

/// Hours of one work center in some days.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Hours {
    /// Hours of run time.
    pub run: Decimal,
    /// Hours of setup time.
    pub setup: Decimal,
}

impl Hours {
    fn total(self) -> Result<Decimal, DemandFault> {
        in_range(self.run.checked_add(self.setup))
    }
}

/// The orders of one site in the main part.
#[derive(Debug, Clone)]
pub(super) struct SiteOrders {
    /// Number of orders.
    pub(super) orders: u32,
    /// Lines of each order, at most the number of items.
    pub(super) lines: usize,
    /// Position in the paths of each chosen item. Absent for an item without a source.
    pub(super) items: Vec<Option<usize>>,
    /// Working days, counted from the first day of the main part.
    pub(super) days: Vec<u32>,
}

impl SiteOrders {
    /// Returns the average number of orders that have at least one of some chosen items.
    ///
    /// Each line of an order has another item. All lines of an order have one date.
    fn with_one_of(&self, wanted: usize) -> Decimal {
        let mut without = Decimal::ONE;
        for line in 0..self.lines {
            let left = self.items.len() - line;
            let others = left.saturating_sub(wanted);
            without = without * Decimal::from(others) / Decimal::from(left);
        }
        Decimal::from(self.orders) * (Decimal::ONE - without)
    }
}

/// Returns the average number of periods that have at least one of some orders.
///
/// Each order is in one of the periods by chance: `P * (1 - (1 - 1 / P)^n)`. The number of
/// orders is an average. Its fraction is the chance of one more order.
fn expected_periods(periods: u32, orders: Decimal) -> Decimal {
    if periods == 0 {
        return Decimal::ZERO;
    }
    let all = Decimal::from(periods);
    let mut empty = Decimal::ONE - orders.fract() / all;
    let mut base = Decimal::ONE - Decimal::ONE / all;
    let mut left = u64::try_from(orders.trunc()).unwrap_or(u64::MAX);
    while left > 0 {
        if left % 2 == 1 {
            empty *= base;
        }
        base *= base;
        left /= 2;
    }
    all * (Decimal::ONE - empty)
}

/// Returns for each item how many periods of the main part have a need of it on average.
///
/// A part gets the orders of every sold item whose BOM contains it. Only the periods with a
/// working day of a site that sells such an item can have an order.
pub(super) fn average_periods(factory: &Factory, sites: &[SiteOrders]) -> Vec<Decimal> {
    let mut orders = vec![Decimal::ZERO; factory.goods.len()];
    let mut sellers = vec![Vec::new(); orders.len()];
    // The number of the last sold item that reached each position.
    let mut reached = vec![0_usize; orders.len()];
    let mut number = 0;
    for (at, site) in sites.iter().enumerate() {
        let mut wanted = vec![0_usize; orders.len()];
        for sold in site.items.iter().flatten() {
            number += 1;
            let mut open = vec![*sold];
            reached[*sold] = number;
            while let Some(position) = open.pop() {
                wanted[position] += 1;
                for part in factory.paths.uses(position) {
                    if reached[part] != number {
                        reached[part] = number;
                        open.push(part);
                    }
                }
            }
        }
        let mut known = BTreeMap::new();
        for (position, wanted) in wanted.into_iter().enumerate().filter(|row| row.1 > 0) {
            orders[position] += *known
                .entry(wanted)
                .or_insert_with(|| site.with_one_of(wanted));
            sellers[position].push(at);
        }
    }
    let mut known = BTreeMap::new();
    let rows = orders.into_iter().zip(sellers).zip(&factory.goods);
    rows.map(|((orders, sellers), good)| {
        let days = sellers.clone();
        let count = known.entry((sellers, good.period_days)).or_insert_with(|| {
            let days = days.into_iter().flat_map(|at| &sites[at].days);
            let periods: BTreeSet<_> = days.map(|day| day / good.period_days).collect();
            u32::try_from(periods.len()).unwrap_or(u32::MAX)
        });
        expected_periods(*count, orders)
    })
    .collect()
}

/// Returns for each item how many periods of `days` really have a need of it.
///
/// `dates` are the need dates of each sold item. A part has the dates of its parents,
/// because the lead times move all needs of a period together.
fn dated_periods(factory: &Factory, dates: &[(usize, u32)], days: u32) -> Vec<Decimal> {
    let words = usize::try_from(days.div_ceil(u64::BITS)).unwrap_or(usize::MAX);
    let mut found = vec![Vec::<u64>::new(); factory.goods.len()];
    for (position, day) in dates {
        let row = &mut found[*position];
        row.resize(words, 0);
        let word = usize::try_from(day / u64::BITS).unwrap_or(usize::MAX);
        row[word] |= 1 << (day % u64::BITS);
    }
    let mut counts = Vec::with_capacity(found.len());
    // Every item comes before its parts.
    for (position, good) in factory.goods.iter().enumerate() {
        let row = std::mem::take(&mut found[position]);
        if row.is_empty() {
            counts.push(Decimal::ZERO);
            continue;
        }
        for part in factory.paths.uses(position) {
            let used = &mut found[part];
            used.resize(words, 0);
            for (used, own) in used.iter_mut().zip(&row) {
                *used |= own;
            }
        }
        let needed = (0..days).filter(|day| {
            let word = usize::try_from(day / u64::BITS).unwrap_or(usize::MAX);
            row[word] & (1 << (day % u64::BITS)) != 0
        });
        let mut last = None;
        let mut count = 0_u32;
        for day in needed {
            let period = day / good.period_days;
            count += u32::from(last != Some(period));
            last = Some(period);
        }
        counts.push(count.into());
    }
    counts
}

/// Why the hours of a demand are not known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HoursFault {
    /// The item at this position needs more lots in one period than MRP allows.
    TooManyLots(usize),
    /// A quantity or a time is outside the numbers.
    OutOfRange,
}

impl From<DemandFault> for HoursFault {
    fn from(_: DemandFault) -> Self {
        Self::OutOfRange
    }
}

/// Returns the number of lots of an item. It can have decimal places, because it is an average.
fn lots(
    (smallest, largest): (Decimal, Option<Decimal>),
    started: Decimal,
    periods: Decimal,
) -> Option<Decimal> {
    let full = match largest {
        Some(largest) => started.checked_div(largest)?,
        None => Decimal::ZERO,
    };
    let mut lots = full.max(periods);
    if smallest > Decimal::ZERO {
        lots = lots.min(started.checked_div(smallest)?);
    }
    Some(lots.max(Decimal::ONE))
}

/// Calls `add` with the position of each needed item, of a work center and its hours.
fn each_step(
    factory: &Factory,
    needs: &[Need],
    periods: &[Decimal],
    estimate: bool,
    mut add: impl FnMut(usize, usize, Hours) -> Result<(), DemandFault>,
) -> Result<(), HoursFault> {
    for (position, good) in factory.goods.iter().enumerate() {
        let need = &needs[position];
        let units = in_range(need.common.checked_add(need.other))?;
        if units.is_zero() {
            continue;
        }
        let started = factory.paths.started(position, units).map_err(too_large)?;
        if estimate && let Some(largest) = good.largest {
            let most = largest.checked_mul(Decimal::from(mrp_core::lot_sizing::MAX_LOTS_PER_DAY));
            let most =
                most.and_then(|units| units.checked_mul(periods[position].max(Decimal::ONE)));
            if most.is_some_and(|most| started > most) {
                return Err(HoursFault::TooManyLots(position));
            }
        }
        if good.steps.is_empty() {
            continue;
        }
        let limits = (good.smallest, good.largest);
        let lots = in_range(lots(limits, started, periods[position]))?;
        for step in &good.steps {
            let setup = lots.checked_mul(step.setup_s);
            let hours = Hours {
                run: in_range(
                    started
                        .checked_mul(step.input_rate)
                        .and_then(|n| n.checked_div(step.run_rate)),
                )?,
                setup: in_range(setup.and_then(|s| s.checked_div(SECONDS_PER_HOUR)))?,
            };
            add(position, step.center, hours)?;
        }
    }
    Ok(())
}

fn add_to(sum: &mut Hours, hours: Hours) -> Result<(), DemandFault> {
    sum.run = in_range(sum.run.checked_add(hours.run))?;
    sum.setup = in_range(sum.setup.checked_add(hours.setup))?;
    Ok(())
}

/// Returns the hours of each work center for the needs of all items.
pub(super) fn hours(
    factory: &Factory,
    needs: &[Need],
    periods: &[Decimal],
) -> Result<Vec<Hours>, HoursFault> {
    let mut centers = vec![Hours::default(); factory.centers.len()];
    each_step(factory, needs, periods, true, |_, center, hours| {
        add_to(&mut centers[center], hours)
    })?;
    Ok(centers)
}

/// Returns the normal open hours of a work center in some days.
fn open_hours(factory: &Factory, center: usize, days: u32) -> Decimal {
    let seconds = Decimal::from(factory.centers[center].week_s) * Decimal::from(days);
    seconds / (Decimal::from(DAYS_PER_WEEK) * SECONDS_PER_HOUR)
}

/// Returns the load in percent, or nothing for a work center without open hours.
fn percent(hours: Decimal, open: Decimal) -> Result<Option<Decimal>, DemandFault> {
    if open.is_zero() {
        return Ok(None);
    }
    let share = hours.checked_mul(Decimal::ONE_HUNDRED);
    in_range(share.and_then(|hours| hours.checked_div(open))).map(Some)
}

/// Returns the work center with the highest load and its percent.
///
/// The first one in the order of the keys wins. A work center without open hours does not
/// count, because the start data of a run reports it.
pub(super) fn busiest(
    factory: &Factory,
    hours: &[Hours],
    days: u32,
) -> Result<Option<(usize, Decimal)>, DemandFault> {
    let mut found: Option<(usize, Decimal)> = None;
    for (center, hours) in hours.iter().enumerate() {
        let hours = hours.total()?;
        let load = percent(hours, open_hours(factory, center, days))?;
        let load = load.filter(|load| *load > Decimal::ZERO);
        if let Some(load) = load
            && found.is_none_or(|(_, highest)| load > highest)
        {
            found = Some((center, load));
        }
    }
    Ok(found)
}

/// One sales line of the days whose load counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadLine {
    /// The sold item at its site.
    pub node: NodeKey,
    /// Need date, counted from the first of these days.
    pub day: u32,
    /// Base units.
    pub quantity: Decimal,
}

/// Load of one work center. All numbers have one decimal place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CenterLoad {
    /// Number of the work center.
    pub work_center: String,
    /// Name of the work center.
    pub name: String,
    /// Number of the site.
    pub site: String,
    /// Hours of run time.
    pub run_hours: Decimal,
    /// Hours of setup time.
    pub setup_hours: Decimal,
    /// Normal open hours.
    pub open_hours: Decimal,
    /// Run and setup hours in percent of the open hours. Absent without open hours.
    pub load_pct: Option<Decimal>,
    /// Highest average of six weeks in a row.
    pub top_6_weeks_pct: Option<Decimal>,
    /// Highest average of two weeks in a row.
    pub top_2_weeks_pct: Option<Decimal>,
}

// A total that fits on one day also fits on every individual day.
// Only expand daily component needs if a total can exceed the limit.
fn check_days(factory: &Factory, total: &[Need], lines: &[LoadLine]) -> Result<(), DemandFault> {
    let excess = |needs: &[Need]| -> Result<Option<usize>, DemandFault> {
        for (position, good) in factory.goods.iter().enumerate() {
            let Some(largest) = good.largest else {
                continue;
            };
            let need = &needs[position];
            let units = in_range(need.common.checked_add(need.other))?;
            let started = factory.paths.started(position, units).map_err(too_large)?;
            if largest
                .checked_mul(Decimal::from(mrp_core::lot_sizing::MAX_LOTS_PER_DAY))
                .is_some_and(|limit| started > limit)
            {
                return Ok(Some(position));
            }
        }
        Ok(None)
    };
    if excess(total)?.is_none() {
        return Ok(());
    }
    let mut days = BTreeMap::<_, Vec<_>>::new();
    for line in lines {
        if let Some(position) = factory.paths.position(&line.node) {
            days.entry(line.day)
                .or_default()
                .push((position, line.quantity));
        }
    }
    let mut needs = vec![Need::default(); total.len()];
    for rows in days.values() {
        needs.fill(Need::default());
        for &(position, quantity) in rows {
            needs[position]
                .add(quantity, Decimal::ZERO)
                .map_err(too_large)?;
        }
        factory.paths.pass_on(&mut needs).map_err(too_large)?;
        if let Some(position) = excess(&needs)? {
            return Err(DemandFault::LargeQuantity {
                item: factory.goods[position].item.clone(),
            });
        }
    }
    Ok(())
}

/// Calculates the load that sales lines give each work center, the highest load first.
///
/// Give the lines of all `days` in any order. The weeks begin with the first day, and an
/// incomplete last week has no part in the values of the top. If there are fewer weeks than
/// six or two, all of them count. Without a complete week, the values of the top are those of
/// all days.
///
/// The hours of an item in a week follow its need in this week. The work comes earlier than
/// the need and over more days, so the values of the top are an upper estimate.
///
/// # Errors
///
/// Returns [DemandFault::LargeQuantity] for an item that exceeds the lot limit on one day, and
/// [DemandFault::OutOfRange].
///
/// # Panics
///
/// Panics if a line is not in the days.
pub fn of_lines(
    factory: &Factory,
    lines: &[LoadLine],
    days: u32,
) -> Result<Vec<CenterLoad>, DemandFault> {
    let paths = &factory.paths;
    let mut total = vec![Need::default(); paths.nodes().len()];
    let mut weeks = BTreeMap::<u32, BTreeMap<usize, Decimal>>::new();
    let mut dates = Vec::new();
    for line in lines {
        assert!(line.day < days, "a line must be due in the {days} days");
        // Without a source, nobody makes the item.
        let Some(position) = paths.position(&line.node) else {
            continue;
        };
        dates.push((position, line.day));
        let need = &mut total[position];
        need.add(line.quantity, Decimal::ZERO).map_err(too_large)?;
        let week = weeks.entry(line.day / DAYS_PER_WEEK).or_default();
        let units = week.entry(position).or_default();
        *units = in_range(units.checked_add(line.quantity))?;
    }
    let periods = dated_periods(factory, &dates, days);
    paths.pass_on(&mut total).map_err(too_large)?;
    check_days(factory, &total, lines)?;
    let mut centers = vec![Hours::default(); factory.centers.len()];
    let mut steps = vec![Vec::new(); total.len()];
    let split = each_step(
        factory,
        &total,
        &periods,
        false,
        |position, center, hours| {
            steps[position].push((center, hours.total()?));
            add_to(&mut centers[center], hours)
        },
    );
    split.map_err(|fault| match fault {
        HoursFault::TooManyLots(position) => DemandFault::LargeQuantity {
            item: factory.goods[position].item.clone(),
        },
        HoursFault::OutOfRange => DemandFault::OutOfRange,
    })?;

    let complete = days / DAYS_PER_WEEK;
    let mut weekly = Vec::new();
    for week in 0..complete {
        let mut hours = vec![Decimal::ZERO; centers.len()];
        let mut needs = vec![Need::default(); total.len()];
        for (position, units) in weeks.get(&week).into_iter().flatten() {
            needs[*position].common = *units;
        }
        paths.pass_on(&mut needs).map_err(too_large)?;
        for (position, steps) in steps.iter().enumerate() {
            let units = needs[position].common;
            if units.is_zero() {
                continue;
            }
            for (center, all) in steps {
                let part = all.checked_mul(units);
                let part = in_range(part.and_then(|h| h.checked_div(total[position].common)))?;
                hours[*center] = in_range(hours[*center].checked_add(part))?;
            }
        }
        weekly.push(hours);
    }

    let mut rows = Vec::with_capacity(centers.len());
    for (at, (center, hours)) in factory.centers.iter().zip(&centers).enumerate() {
        let open = open_hours(factory, at, days);
        let load = percent(hours.total()?, open)?;
        let top = |weeks: usize| -> Result<_, DemandFault> {
            let weeks = weeks.min(weekly.len());
            if weeks == 0 {
                return Ok(load);
            }
            let mut highest = Decimal::ZERO;
            for part in weekly.windows(weeks) {
                let sum = part.iter().try_fold(Decimal::ZERO, |sum, hours| {
                    in_range(sum.checked_add(hours[at]))
                })?;
                highest = highest.max(sum);
            }
            let days = u32::try_from(weeks).unwrap_or(u32::MAX) * DAYS_PER_WEEK;
            percent(highest, open_hours(factory, at, days))
        };
        let row = CenterLoad {
            work_center: center.number.clone(),
            name: center.name.clone(),
            site: center.site.clone(),
            run_hours: one_place(hours.run),
            setup_hours: one_place(hours.setup),
            open_hours: one_place(open),
            load_pct: load.map(one_place),
            top_6_weeks_pct: top(6)?.map(one_place),
            top_2_weeks_pct: top(2)?.map(one_place),
        };
        rows.push((load, row));
    }
    // The numbers decide about equal loads, so the keys of a database have no effect.
    rows.sort_by(|(a, left), (b, right)| {
        let names = |row: &CenterLoad| (row.site.clone(), row.work_center.clone());
        b.cmp(a).then_with(|| names(left).cmp(&names(right)))
    });
    Ok(rows.into_iter().map(|(_, row)| row).collect())
}

fn one_place(value: Decimal) -> Decimal {
    value.round_dp_with_strategy(1, RoundingStrategy::MidpointAwayFromZero)
}

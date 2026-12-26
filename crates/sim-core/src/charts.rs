//! Values of each day, week and sales line for charts.
//!
//! A [ChartPlan] says before the first trial what every trial records. The
//! rows have one value for each trial, in the order of the trials. So a reader
//! can calculate each statistic from the trials and never from another
//! statistic. Fixed limits keep the rows and the memory small.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use chrono::{Datelike, Days, NaiveDate};
use mrp_core::ExtKey;
use rust_decimal::Decimal;
use sched_core::SchedTime;
use serde::Serialize;

use crate::basis::{CostBasis, Period, Place, per, plus, times};
use crate::calendar::SimClock;
use crate::input::Case;
use crate::result::round_stored;
use crate::stats::{Holdings, LineEnd};
use crate::stock::add;
use crate::world::OpenSale;
use crate::{SimError, error};

/// Most rows of [Charts::days].
const MAX_DAY_ROWS: usize = 50_000;
/// Most days of all cases and trials.
const MAX_DAY_VALUES: usize = 400_000;
/// Most rows of [Charts::site_days].
const MAX_SITE_ROWS: usize = 25_000;
/// Most days of all cases, sites and trials.
const MAX_SITE_VALUES: usize = 300_000;
/// Most rows of [Charts::lines].
const MAX_LINE_ROWS: usize = 100_000;
/// Most results of a sales line in all cases and trials.
const MAX_LINE_VALUES: usize = 4_000_000;
/// Most rows of [Charts::item_stock].
const MAX_STOCK_ROWS: usize = 50_000;
/// Most weeks of an item at a site in all cases and trials.
const MAX_STOCK_VALUES: usize = 2_000_000;

/// The order and the customer of a sales line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SalesLineOwner {
    /// Order that contains the line.
    pub sales_order_id: ExtKey,
    /// Customer of the order.
    pub customer_id: ExtKey,
    /// Numbers of the order and of the line. Absent for an order of the database, whose
    /// number can change.
    pub numbers: Option<(String, String)>,
}

/// The rows of all completed cases.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Charts {
    /// One row for each case and counted day.
    pub days: Vec<DayRow>,
    /// One row for each case, site and counted day.
    pub site_days: Vec<SiteDayRow>,
    /// One row for each case and sales line with a need date in the counted days.
    pub lines: Vec<LineRow>,
    /// One row for each case, recorded item, site and calendar week.
    pub item_stock: Vec<StockRow>,
}

/// Values of one day in one case, with one element for each trial.
///
/// A value is the average over all seconds of the day at standard cost. The
/// field names are the column names of `sim_daily`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DayRow {
    /// The number of the policy, from 1.
    pub policy_number: u32,
    /// The number of the condition, from 1.
    pub condition_number: u32,
    /// The date.
    pub day: NaiveDate,
    /// Counted length of the local day.
    pub seconds: u32,
    /// Stock of purchased items.
    pub purchased_value: Vec<Decimal>,
    /// Stock of assemblies used in other items.
    pub assembly_value: Vec<Decimal>,
    /// Stock of finished items.
    pub finished_value: Vec<Decimal>,
    /// The complete stock.
    pub stock_value: Vec<Decimal>,
    /// Work in progress.
    pub wip_value: Vec<Decimal>,
    /// Goods in transit.
    pub transit_value: Vec<Decimal>,
    /// Received goods that are not usable yet.
    pub processing_value: Vec<Decimal>,
    /// Lines at the end of the day with a counted release that is due and not shipped.
    pub open_late_lines: Vec<u32>,
}

/// Values of one site on one day in one case, with one element for each trial.
///
/// The stock value is the average over all seconds of the day at standard cost.
/// The other values are sums over the jobs and the shipments of the site. A job
/// that ends exactly at midnight counts on the day before, and a shipment on the
/// new day. The field names are the column names of `sim_site_daily`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SiteDayRow {
    /// The number of the policy, from 1.
    pub policy_number: u32,
    /// The number of the condition, from 1.
    pub condition_number: u32,
    /// The site.
    pub site_location_id: ExtKey,
    /// The date.
    pub day: NaiveDate,
    /// Counted length of the local day.
    pub seconds: u32,
    /// The complete stock of the site.
    pub stock_value: Vec<Decimal>,
    /// Good units of the completed jobs at standard cost.
    pub output_standard_cost: Vec<Decimal>,
    /// Cost of the completed jobs with parts at standard cost.
    pub job_cost_at_standard: Vec<Decimal>,
    /// Cost difference of these jobs from the scrap.
    pub cause_scrap: Vec<Decimal>,
    /// Shipped goods at standard cost.
    pub shipped_value: Vec<Decimal>,
}

/// The results of one sales line in one case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineRow {
    /// The number of the policy, from 1.
    pub policy_number: u32,
    /// The number of the condition, from 1.
    pub condition_number: u32,
    /// The sales line.
    pub sales_order_line_id: ExtKey,
    /// Its order and its customer.
    pub owner: SalesLineOwner,
    /// The sold item.
    pub item_id: ExtKey,
    /// The site that ships.
    pub site_location_id: ExtKey,
    /// The first need date of the counted releases.
    pub need_date: NaiveDate,
    /// Units to ship of the counted releases.
    pub quantity: Decimal,
    /// Standard cost of one unit at this site, not rounded. Absent without a source.
    pub standard_cost: Option<Decimal>,
    /// One result for each trial.
    pub results: Vec<LineResult>,
}

/// What happened to a sales line in one trial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineResult {
    /// Every counted release was shipped.
    Shipped {
        /// Calendar days late of the latest release, zero if the line was on time.
        days_late: u16,
    },
    /// At least one counted release was not shipped at the end of the last extra day.
    NotShipped {
        /// Calendar days from the need date to the last counted day, the most of these releases.
        open_days: u16,
    },
}

/// Usable units of one item at one site in one week, with one element for each trial.
///
/// The field names are the column names of `sim_item_stock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StockRow {
    /// The number of the policy, from 1.
    pub policy_number: u32,
    /// The number of the condition, from 1.
    pub condition_number: u32,
    /// The item.
    pub item_id: ExtKey,
    /// The site.
    pub site_location_id: ExtKey,
    /// The Monday of the calendar week.
    pub week: NaiveDate,
    /// Counted seconds of the week.
    pub seconds: u32,
    /// Standard cost of one unit, not rounded.
    pub standard_cost: Decimal,
    /// Average units in all demand pools.
    pub quantity: Vec<Decimal>,
    /// Seconds of the week without a usable unit.
    pub empty_seconds: Vec<u32>,
}

/// What one trial recorded, in the order of the rows of its case.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrialCharts {
    /// One entry for each counted day.
    pub days: Vec<DayValues>,
    /// The days of one site after those of the other.
    pub site_days: Vec<SiteDayValues>,
    /// One entry for each counted sales line.
    pub lines: Vec<LineResult>,
    /// The weeks of one recorded item and site after those of the other.
    pub item_stock: Vec<StockValues>,
}

/// Values of one day in one trial. The names are those of [DayRow].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[expect(missing_docs, reason = "DayRow explains the same names")]
pub struct DayValues {
    pub purchased_value: Decimal,
    pub assembly_value: Decimal,
    pub finished_value: Decimal,
    pub stock_value: Decimal,
    pub wip_value: Decimal,
    pub transit_value: Decimal,
    pub processing_value: Decimal,
    pub open_late_lines: u32,
}

/// Values of one site on one day in one trial. The names are those of [SiteDayRow].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[expect(missing_docs, reason = "SiteDayRow explains the same names")]
pub struct SiteDayValues {
    pub stock_value: Decimal,
    pub output_standard_cost: Decimal,
    pub job_cost_at_standard: Decimal,
    pub cause_scrap: Decimal,
    pub shipped_value: Decimal,
}

/// Values of one item at one site in one week and trial. The names are those of [StockRow].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[expect(missing_docs, reason = "StockRow explains the same names")]
pub struct StockValues {
    pub quantity: Decimal,
    pub empty_seconds: u32,
}

/// Start data that decides what a run records.
#[derive(Debug, Clone)]
pub struct ChartInput<'a> {
    /// Dates of the run.
    pub clock: &'a SimClock,
    /// Standard costs and counted days.
    pub basis: &'a CostBasis,
    /// Number of trials of each case.
    pub trials: u32,
    /// Each case with its sales. The lines of a case come from its own sales, and
    /// the choice of items from those of the first.
    pub cases: Vec<(Case, &'a [OpenSale])>,
    /// Order and customer of each sales line.
    pub owners: &'a BTreeMap<ExtKey, SalesLineOwner>,
    /// Items whose stock comes first, in this order.
    pub stock_items: Vec<ExtKey>,
}

/// A part of the counted time.
#[derive(Debug, Clone, Copy)]
struct Span {
    /// The day, or the Monday of the week.
    date: NaiveDate,
    seconds: u32,
}

/// Decides what every trial records.
///
/// It depends only on the start data, so it is equal for all trials.
#[derive(Debug)]
pub struct ChartPlan {
    cases: Vec<Case>,
    trials: usize,
    // The factory can work on after these days. Only their values count.
    period: Period,
    days: Vec<Span>,
    day_ends: Vec<SchedTime>,
    weeks: Vec<Span>,
    week_ends: Vec<SchedTime>,
    // Recorded sites, and the number of the site of each place of the basis.
    sites: Vec<ExtKey>,
    site_of: Vec<usize>,
    // Whether the trials record the sales lines. False above the limits.
    has_lines: bool,
    // One list for each case, sorted by line, until the rows leave the plan.
    lines: Vec<Vec<LineRow>>,
    // Recorded places of the basis, and the number of each place in this list.
    places: Vec<usize>,
    numbers: Vec<Option<usize>>,
    warnings: Vec<String>,
}

fn seconds(from: SchedTime, until: SchedTime) -> Result<u32, SimError> {
    u32::try_from(until.0 - from.0).map_err(|_| error::invalid_clock("a day has no length"))
}

/// Returns the Monday of the week of a date.
fn monday(date: NaiveDate) -> NaiveDate {
    let days = date.weekday().num_days_from_monday();
    // Only the first days of the calendar of chrono have no Monday.
    date.checked_sub_days(Days::new(days.into()))
        .unwrap_or(date)
}

impl ChartPlan {
    /// Chooses the days, sites, sales lines and items within the limits.
    ///
    /// Above a limit, the plan has only a warning and never builds the rows.
    ///
    /// An item is recorded at all its sites or not at all. The given items come
    /// first. The items with counted sales follow, the highest sales value
    /// first. The choice stops at the first item that does not fit.
    ///
    /// # Errors
    ///
    /// Returns invalid start data if a recorded sales line has no owner. Also
    /// fails if the clock does not contain the counted days or if a sum is too
    /// large.
    pub fn new(input: &ChartInput<'_>) -> Result<Self, SimError> {
        let period = input.basis.period();
        let trials = usize::try_from(input.trials).unwrap_or(usize::MAX);
        let cases = input.cases.len();
        let mut plan = Self {
            cases: input.cases.iter().map(|(case, _)| *case).collect(),
            trials,
            period,
            days: Vec::new(),
            day_ends: Vec::new(),
            weeks: Vec::new(),
            week_ends: Vec::new(),
            sites: Vec::new(),
            site_of: Vec::new(),
            has_lines: false,
            lines: vec![Vec::new(); cases],
            places: Vec::new(),
            numbers: Vec::new(),
            warnings: Vec::new(),
        };
        plan.cut(input.clock, input.basis)?;

        // Count first. The rows of many cases need much memory.
        let rows = input.cases.iter().map(|(_, sales)| {
            let lines = counted(period, sales).map(|sale| &sale.line);
            lines.collect::<BTreeSet<_>>().len()
        });
        let rows = rows.sum::<usize>();
        let values = rows.saturating_mul(trials);
        if let Some(limit) = exceeded(rows, values, MAX_LINE_ROWS, MAX_LINE_VALUES) {
            plan.warnings.push(format!(
                "The charts have no single sales lines, because their results need {limit}."
            ));
        } else {
            plan.has_lines = true;
            let cases = input.cases.iter();
            plan.lines = cases
                .map(|(case, sales)| line_rows(input, sales, *case))
                .collect::<Result<_, _>>()?;
        }

        plan.choose_items(input)?;

        let rows = plan.days.len().saturating_mul(cases);
        let values = rows.saturating_mul(trials);
        if let Some(limit) = exceeded(rows, values, MAX_DAY_ROWS, MAX_DAY_VALUES) {
            plan.warnings.push(format!(
                "The charts have no values by day or site, because the days of all policies need {limit}."
            ));
            plan.days.clear();
            plan.day_ends.clear();
        } else {
            plan.choose_sites(input.basis);
        }
        Ok(plan)
    }

    // Fills the days and weeks. A week can begin before the counted time or end after it.
    fn cut(&mut self, clock: &SimClock, basis: &CostBasis) -> Result<(), SimError> {
        let period = basis.period();
        let mut from = period.counted_from();
        let mut date = period.first_date();
        while date < period.end_date() {
            let next = date.succ_opt();
            let next = next.ok_or_else(|| error::outside_clock("the end of the run"))?;
            let until = clock.day(next)?.first_midnight_at;
            let length = seconds(from, until)?;
            self.days.push(Span {
                date,
                seconds: length,
            });
            self.day_ends.push(until);
            let week = monday(date);
            match (self.weeks.last_mut(), self.week_ends.last_mut()) {
                (Some(last), Some(end)) if last.date == week => {
                    last.seconds += length;
                    *end = until;
                }
                _ => {
                    self.weeks.push(Span {
                        date: week,
                        seconds: length,
                    });
                    self.week_ends.push(until);
                }
            }
            (from, date) = (until, next);
        }
        Ok(())
    }

    /// Chooses every site with an item that has a standard cost, or none.
    fn choose_sites(&mut self, basis: &CostBasis) {
        let site = |place: &Place| place.node.site_location_id.clone();
        let sites: BTreeSet<_> = basis.places().iter().map(site).collect();
        let sites: Vec<_> = sites.into_iter().collect();
        let rows = self.days.len() * sites.len();
        let rows = rows.saturating_mul(self.cases.len());
        let values = rows.saturating_mul(self.trials);
        if let Some(limit) = exceeded(rows, values, MAX_SITE_ROWS, MAX_SITE_VALUES) {
            self.warnings.push(format!(
                "The charts have no values by site, because they need {limit}."
            ));
            return;
        }
        let number = |place: &Place| {
            let site = &place.node.site_location_id;
            sites.partition_point(|row| row < site)
        };
        self.site_of = basis.places().iter().map(number).collect();
        self.sites = sites;
    }

    fn choose_items(&mut self, input: &ChartInput<'_>) -> Result<(), SimError> {
        let basis = input.basis;
        let period = basis.period();
        // One choice for the run, from the sales of the first case.
        let mut sold = BTreeMap::<&ExtKey, Vec<(usize, Decimal)>>::new();
        let first = input.cases.first();
        for sale in first.map_or(&[][..], |(_, sales)| sales) {
            if !period.contains_date(sale.need_date) {
                continue;
            }
            // An item without a cost never has stock.
            if let Ok(place) = basis.position(&sale.node) {
                let sales = sold.entry(&sale.node.item_id).or_default();
                sales.push((place, sale.quantity));
            }
        }
        let mut by_value = Vec::with_capacity(sold.len());
        for (item, sales) in &mut sold {
            // A sum can round its last digit. Sorted sales always round in the same way.
            sales.sort_unstable();
            let mut sum = Decimal::ZERO;
            for (place, quantity) in sales {
                let value = times(*quantity, basis.places()[*place].standard)?;
                sum = plus(sum, value)?;
            }
            by_value.push((sum, *item));
        }
        by_value.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));

        let mut chosen = BTreeSet::new();
        let mut limit = None;
        let items = input.stock_items.iter();
        for item in items.chain(by_value.iter().map(|(_, item)| *item)) {
            let places = basis.places_of(item);
            if places.len() == 0 || chosen.contains(item) {
                continue;
            }
            let count = self.places.len() + places.len();
            let rows = count
                .saturating_mul(self.weeks.len())
                .saturating_mul(self.cases.len());
            let values = rows.saturating_mul(self.trials);
            limit = exceeded(rows, values, MAX_STOCK_ROWS, MAX_STOCK_VALUES);
            if limit.is_some() {
                break;
            }
            self.places.extend(places);
            chosen.insert(item);
        }
        if let Some(limit) = limit {
            let count = |items: &mut dyn Iterator<Item = &ExtKey>| {
                items.filter(|item| chosen.contains(item)).count()
            };
            let with_sales = format!(
                "{} of {} items with sales",
                count(&mut sold.keys().copied()),
                sold.len()
            );
            let listed = input.stock_items.iter();
            let listed: BTreeSet<_> = listed.filter(|id| basis.places_of(id).len() > 0).collect();
            let found = count(&mut listed.iter().copied());
            let listed = if found < listed.len() {
                format!("{found} of {} chosen items and ", listed.len())
            } else {
                String::new()
            };
            self.warnings.push(format!(
                "The stock history has {listed}{with_sales}, because the next item needs {limit}."
            ));
        }
        // The order of the rows does not depend on the sales.
        self.places.sort_unstable();
        self.numbers = vec![None; basis.places().len()];
        for (number, place) in self.places.iter().enumerate() {
            self.numbers[*place] = Some(number);
        }
        Ok(())
    }

    /// Adds a sentence for the user.
    pub(crate) fn warn(&mut self, warning: String) {
        self.warnings.push(warning);
    }

    /// Returns what the charts leave out, as sentences for the user.
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Returns the recorded sales lines of an item without a standard cost.
    ///
    /// Nobody knows the value of such a line. Ask before the rows leave the plan.
    #[must_use]
    pub fn lines_without_cost(&self) -> BTreeSet<&ExtKey> {
        let rows = self.lines.iter().flatten();
        rows.filter(|row| row.standard_cost.is_none())
            .map(|row| &row.sales_order_line_id)
            .collect()
    }

    pub(crate) fn day_ends(&self) -> &[SchedTime] {
        &self.day_ends
    }

    /// Returns the rows of each case with an empty value for each trial.
    ///
    /// The cases have the order of the input. The sales lines leave the
    /// plan, because a second copy of their texts needs too much memory. Take
    /// the rows once, before the first trial.
    ///
    /// # Panics
    ///
    /// Panics if the rows left the plan before.
    #[must_use]
    pub fn take_rows(&mut self, basis: &CostBasis) -> Vec<Charts> {
        let lines = std::mem::take(&mut self.lines);
        assert_eq!(
            lines.len(),
            self.cases.len(),
            "the rows of the charts can leave the plan only once"
        );
        let lines = lines.into_iter().zip(&self.cases);
        lines
            .map(|(lines, case)| self.rows(basis, *case, lines))
            .collect()
    }

    fn rows(&self, basis: &CostBasis, case: Case, mut lines: Vec<LineRow>) -> Charts {
        let (policy_number, condition_number) = case.numbers();
        let empty = || vec![Decimal::ZERO; self.trials];
        let days = self.days.iter().map(|day| DayRow {
            policy_number,
            condition_number,
            day: day.date,
            seconds: day.seconds,
            purchased_value: empty(),
            assembly_value: empty(),
            finished_value: empty(),
            stock_value: empty(),
            wip_value: empty(),
            transit_value: empty(),
            processing_value: empty(),
            open_late_lines: vec![0; self.trials],
        });
        let site_days = self.sites.iter().flat_map(|site| {
            self.days.iter().map(move |day| SiteDayRow {
                policy_number,
                condition_number,
                site_location_id: site.clone(),
                day: day.date,
                seconds: day.seconds,
                stock_value: empty(),
                output_standard_cost: empty(),
                job_cost_at_standard: empty(),
                cause_scrap: empty(),
                shipped_value: empty(),
            })
        });
        for line in &mut lines {
            line.results = vec![LineResult::Shipped { days_late: 0 }; self.trials];
        }
        let item_stock = self.places.iter().flat_map(|place| {
            let place = &basis.places()[*place];
            self.weeks.iter().map(move |week| StockRow {
                policy_number,
                condition_number,
                item_id: place.node.item_id.clone(),
                site_location_id: place.node.site_location_id.clone(),
                week: week.date,
                seconds: week.seconds,
                standard_cost: place.standard,
                quantity: empty(),
                empty_seconds: vec![0; self.trials],
            })
        });
        Charts {
            days: days.collect(),
            site_days: site_days.collect(),
            lines,
            item_stock: item_stock.collect(),
        }
    }
}

// Describes the first limit that the numbers exceed.
fn exceeded(rows: usize, values: usize, max_rows: usize, max_values: usize) -> Option<String> {
    if rows > max_rows {
        Some(format!("{rows} rows and the limit is {max_rows}"))
    } else if values > max_values {
        Some(format!(
            "{values} values for all trials and the limit is {max_values}"
        ))
    } else {
        None
    }
}

/// Returns the sales with a need date in the counted days.
fn counted(period: Period, sales: &[OpenSale]) -> impl Iterator<Item = &OpenSale> {
    let sales = sales.iter();
    sales.filter(move |sale| period.contains_date(sale.need_date))
}

fn line_rows(
    input: &ChartInput<'_>,
    sales: &[OpenSale],
    case: Case,
) -> Result<Vec<LineRow>, SimError> {
    let (policy_number, condition_number) = case.numbers();
    let basis = input.basis;
    let mut rows = BTreeMap::<&ExtKey, LineRow>::new();
    for sale in counted(basis.period(), sales) {
        match rows.entry(&sale.line) {
            Entry::Occupied(mut row) => {
                let row = row.get_mut();
                row.need_date = row.need_date.min(sale.need_date);
                row.quantity = add(row.quantity, sale.quantity)?;
            }
            Entry::Vacant(place) => {
                let owner = input.owners.get(&sale.line).ok_or_else(|| {
                    error::invalid_start(format!("sales line {} has no order", sale.line.0))
                })?;
                let node = basis.position(&sale.node).ok();
                place.insert(LineRow {
                    policy_number,
                    condition_number,
                    sales_order_line_id: sale.line.clone(),
                    owner: owner.clone(),
                    item_id: sale.node.item_id.clone(),
                    site_location_id: sale.node.site_location_id.clone(),
                    need_date: sale.need_date,
                    quantity: sale.quantity,
                    standard_cost: node.map(|node| basis.places()[node].standard),
                    results: Vec::new(),
                });
            }
        }
    }
    Ok(rows.into_values().collect())
}

impl Charts {
    /// Writes the values of a trial into its place, from zero.
    ///
    /// # Panics
    ///
    /// Panics if the trial recorded other rows than the plan, because that shows a program error.
    pub(crate) fn record(&mut self, trial: usize, values: TrialCharts) {
        assert_eq!(
            (
                self.days.len(),
                self.site_days.len(),
                self.lines.len(),
                self.item_stock.len()
            ),
            (
                values.days.len(),
                values.site_days.len(),
                values.lines.len(),
                values.item_stock.len()
            ),
            "trial {} recorded other days, sites, lines or weeks than the plan",
            trial + 1
        );
        for (row, day) in self.days.iter_mut().zip(values.days) {
            row.purchased_value[trial] = day.purchased_value;
            row.assembly_value[trial] = day.assembly_value;
            row.finished_value[trial] = day.finished_value;
            row.stock_value[trial] = day.stock_value;
            row.wip_value[trial] = day.wip_value;
            row.transit_value[trial] = day.transit_value;
            row.processing_value[trial] = day.processing_value;
            row.open_late_lines[trial] = day.open_late_lines;
        }
        for (row, day) in self.site_days.iter_mut().zip(values.site_days) {
            row.stock_value[trial] = day.stock_value;
            row.output_standard_cost[trial] = day.output_standard_cost;
            row.job_cost_at_standard[trial] = day.job_cost_at_standard;
            row.cause_scrap[trial] = day.cause_scrap;
            row.shipped_value[trial] = day.shipped_value;
        }
        for (row, result) in self.lines.iter_mut().zip(values.lines) {
            row.results[trial] = result;
        }
        for (row, week) in self.item_stock.iter_mut().zip(values.item_stock) {
            row.quantity[trial] = week.quantity;
            row.empty_seconds[trial] = week.empty_seconds;
        }
    }

    /// Adds the rows of the next case.
    pub(crate) fn append(&mut self, mut other: Self) {
        self.days.append(&mut other.days);
        self.site_days.append(&mut other.site_days);
        self.lines.append(&mut other.lines);
        self.item_stock.append(&mut other.item_stock);
    }
}

/// The last change of a value, and the day or week that contains it.
#[derive(Debug, Clone, Copy)]
struct Cursor {
    since: SchedTime,
    span: usize,
}

impl Cursor {
    const START: Self = Self {
        since: SchedTime(0),
        span: 0,
    };

    /// Cuts the counted time since the last change at the end of each span.
    ///
    /// `add` gets the number of the span and the seconds.
    fn move_to(
        &mut self,
        now: SchedTime,
        counted_from: SchedTime,
        ends: &[SchedTime],
        mut add: impl FnMut(usize, u32) -> Result<(), SimError>,
    ) -> Result<(), SimError> {
        let mut from = self.since.max(counted_from);
        self.since = now;
        while from < now
            && let Some(end) = ends.get(self.span)
        {
            let until = now.min(*end);
            add(self.span, seconds(from, until)?)?;
            if until == *end {
                self.span += 1;
            }
            from = until;
        }
        Ok(())
    }
}

/// The weeks of one recorded item at one site.
#[derive(Debug)]
struct ItemTrack {
    cursor: Cursor,
    // Units times seconds until the end of the trial.
    weeks: Vec<StockValues>,
}

/// The days of one recorded site.
#[derive(Debug)]
struct SiteTrack {
    cursor: Cursor,
    /// The present stock at standard cost.
    value: Decimal,
    // The stock value is value times seconds until the end of the trial.
    days: Vec<SiteDayValues>,
}

/// Records one trial beside the ledger.
///
/// The calls need the time of the ledger. Nothing after the counted days
/// changes a value, also if the factory works on.
#[derive(Debug)]
pub(crate) struct Recorder<'a> {
    plan: &'a ChartPlan,
    items: Vec<ItemTrack>,
    sites: Vec<SiteTrack>,
}

impl<'a> Recorder<'a> {
    pub(crate) fn new(plan: &'a ChartPlan) -> Self {
        let item = |_: &usize| ItemTrack {
            cursor: Cursor::START,
            weeks: vec![StockValues::default(); plan.weeks.len()],
        };
        let site = |_: &ExtKey| SiteTrack {
            cursor: Cursor::START,
            value: Decimal::ZERO,
            days: vec![SiteDayValues::default(); plan.days.len()],
        };
        Self {
            plan,
            items: plan.places.iter().map(item).collect(),
            sites: plan.sites.iter().map(site).collect(),
        }
    }

    /// Counts the stock of a place until now and then changes its value.
    ///
    /// `units` are those before the change.
    pub(crate) fn stock(
        &mut self,
        place: usize,
        units: Decimal,
        change: Decimal,
        now: SchedTime,
    ) -> Result<(), SimError> {
        if let Some(number) = self.plan.numbers[place] {
            self.count_item(number, units, now)?;
        }
        if let Some(site) = self.plan.site_of.get(place) {
            self.count_site(*site, now)?;
            let value = &mut self.sites[*site].value;
            *value = add(*value, change)?;
        }
        Ok(())
    }

    fn count_item(
        &mut self,
        number: usize,
        units: Decimal,
        now: SchedTime,
    ) -> Result<(), SimError> {
        let ItemTrack { cursor, weeks } = &mut self.items[number];
        let from = self.plan.period.counted_from();
        cursor.move_to(now, from, &self.plan.week_ends, |week, seconds| {
            let week = &mut weeks[week];
            week.quantity = plus(week.quantity, times(units, seconds.into())?)?;
            if units.is_zero() {
                week.empty_seconds += seconds;
            }
            Ok(())
        })
    }

    fn count_site(&mut self, site: usize, now: SchedTime) -> Result<(), SimError> {
        let SiteTrack {
            cursor,
            value,
            days,
        } = &mut self.sites[site];
        let from = self.plan.period.counted_from();
        cursor.move_to(now, from, &self.plan.day_ends, |day, seconds| {
            let area = &mut days[day].stock_value;
            *area = plus(*area, times(*value, seconds.into())?)?;
            Ok(())
        })
    }

    /// Returns the values of a day at the site of a place, if the run records them.
    fn day_of(&mut self, place: usize, day: usize) -> Option<&mut SiteDayValues> {
        let site = *self.plan.site_of.get(place)?;
        self.sites[site].days.get_mut(day)
    }

    /// Adds a completed job: its output, its cost and its difference from the scrap.
    ///
    /// A job that ends exactly at midnight belongs to the day before.
    pub(crate) fn job(
        &mut self,
        place: usize,
        [output, cost, scrap]: [Decimal; 3],
        now: SchedTime,
    ) -> Result<(), SimError> {
        if !self.plan.period.contains_end(now) {
            return Ok(());
        }
        let day = self.plan.day_ends.partition_point(|end| *end < now);
        if let Some(day) = self.day_of(place, day) {
            day.output_standard_cost = plus(day.output_standard_cost, output)?;
            day.job_cost_at_standard = plus(day.job_cost_at_standard, cost)?;
            day.cause_scrap = plus(day.cause_scrap, scrap)?;
        }
        Ok(())
    }

    /// Adds the value of a shipment at standard cost to the date of its time.
    ///
    /// A sale can ship from the first midnight of its need date on. So this
    /// midnight belongs to the new day.
    pub(crate) fn shipment(
        &mut self,
        place: usize,
        value: Decimal,
        now: SchedTime,
    ) -> Result<(), SimError> {
        if now < self.plan.period.counted_from() {
            return Ok(());
        }
        // The midnight after the last counted day has no recorded day.
        let day = self.plan.day_ends.partition_point(|end| *end <= now);
        if let Some(day) = self.day_of(place, day) {
            day.shipped_value = plus(day.shipped_value, value)?;
        }
        Ok(())
    }

    /// Closes the trial at the end of the counted days.
    ///
    /// Give the value times seconds of each day, the end of each counted sales
    /// line in the order of their keys, and the units of every place.
    pub(crate) fn finish(
        mut self,
        areas: &[Holdings<Decimal>],
        lines: &[LineEnd],
        units: impl Fn(usize) -> Decimal,
        end_at: SchedTime,
    ) -> Result<TrialCharts, SimError> {
        let plan = self.plan;
        for (number, place) in plan.places.iter().enumerate() {
            self.count_item(number, units(*place), end_at)?;
        }
        for site in 0..plan.sites.len() {
            self.count_site(site, end_at)?;
        }
        let average = |area: Decimal, seconds: u32| per(area, seconds.into()).map(round_stored);
        let mut item_stock = Vec::with_capacity(plan.places.len() * plan.weeks.len());
        for track in &self.items {
            for (values, week) in track.weeks.iter().zip(&plan.weeks) {
                item_stock.push(StockValues {
                    quantity: average(values.quantity, week.seconds)?,
                    ..*values
                });
            }
        }
        let mut site_days = Vec::with_capacity(plan.sites.len() * plan.days.len());
        for track in &self.sites {
            for (values, day) in track.days.iter().zip(&plan.days) {
                site_days.push(SiteDayValues {
                    stock_value: average(values.stock_value, day.seconds)?,
                    output_standard_cost: round_stored(values.output_standard_cost),
                    job_cost_at_standard: round_stored(values.job_cost_at_standard),
                    cause_scrap: round_stored(values.cause_scrap),
                    shipped_value: round_stored(values.shipped_value),
                });
            }
        }
        let open = open_late_lines(plan, lines);
        let mut days = Vec::with_capacity(plan.days.len());
        for ((area, day), open_late_lines) in areas.iter().zip(&plan.days).zip(open) {
            let average = |area| average(area, day.seconds);
            days.push(DayValues {
                purchased_value: average(area.purchased)?,
                assembly_value: average(area.assembly)?,
                finished_value: average(area.finished)?,
                stock_value: average(area.stock)?,
                wip_value: average(area.wip)?,
                transit_value: average(area.transit)?,
                processing_value: average(area.processing)?,
                open_late_lines,
            });
        }
        let lines = if plan.has_lines {
            lines.iter().map(LineEnd::result).collect()
        } else {
            Vec::new()
        };
        Ok(TrialCharts {
            days,
            site_days,
            lines,
            item_stock,
        })
    }
}

/// Counts for each day the lines with a release that is due and still open.
fn open_late_lines(plan: &ChartPlan, lines: &[LineEnd]) -> Vec<u32> {
    let mut counts = vec![0; plan.days.len()];
    let Some(first) = plan.days.first() else {
        return counts;
    };
    for line in lines {
        let mut counted = 0;
        for (from, until) in line.open_late() {
            let day = |date: NaiveDate| {
                let days = date.signed_duration_since(first.date).num_days();
                usize::try_from(days).unwrap_or_default().min(counts.len())
            };
            // Two open releases of a line count once.
            let (from, until) = (day(*from).max(counted), day(*until));
            for count in counts.iter_mut().take(until).skip(from) {
                *count += 1;
            }
            counted = counted.max(until);
        }
    }
    counts
}

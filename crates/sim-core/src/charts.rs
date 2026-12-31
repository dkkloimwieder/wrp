//! Values of each day, sales line, item and work center for charts.
//!
//! A [ChartPlan] says before the first trial what every trial records. The
//! rows have one value for each trial, in the order of the trials. So a reader
//! can calculate each statistic from the trials and never from another
//! statistic. Fixed limits keep the rows and the memory small. Above most of them, the
//! run has fewer charts. But every run has the stock of every item and the hours of every
//! work center on every day, so a run with too many of these values cannot start.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::sync::Arc;

use chrono::NaiveDate;
use mrp_core::ExtKey;
use rust_decimal::Decimal;
use sched_core::{BookingPhase, SchedTime, TimeInterval};
use serde::Serialize;

use crate::basis::{CostBasis, Period, Place, WorkCenter, per, plus, times};
use crate::calendar::SimClock;
use crate::input::{Case, CaseStart, StartData};
use crate::item_check::{CenterWeekRow, ItemCheckRow};
use crate::late_days::{LateLineRow, LateReasonRow};
use crate::result::round_stored;
use crate::settings::{FaultCode, SettingFault};
use crate::stats::{Holdings, LineEnd};
use crate::stock::add;
use crate::world::{OpenSale, OperationRun, WorkSegment};
use crate::{SimError, error};

/// Most rows of [Charts::days].
const MAX_DAY_ROWS: usize = 50_000;
/// Most days of cases in memory and trials.
pub const MAX_DAY_VALUES: usize = 400_000;
/// Most rows of [Charts::site_days].
const MAX_SITE_ROWS: usize = 25_000;
/// Most days of cases in memory, sites and trials.
pub const MAX_SITE_VALUES: usize = 300_000;
/// Most rows of [Charts::lines].
const MAX_LINE_ROWS: usize = 100_000;
/// Most results of a sales line in cases in memory and trials.
pub const MAX_LINE_VALUES: usize = 4_000_000;
/// Most values of [Charts::item_stock] and [Charts::centers] together.
///
/// This is (items at sites + work centers) * days * cases * trials. A value of an item needs
/// 20 bytes until its case is stored. Count only cases held together.
/// For example, 10,000 items at one site with 90 days,
/// 2 policies and 20 trials have 36 million values.
pub const MAX_DAILY_VALUES: usize = 40_000_000;

/// The order and the customer of a sales line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SalesLineOwner {
    /// Order that contains the line.
    pub sales_order_id: ExtKey,
    /// Customer of the order.
    pub customer_id: ExtKey,
    /// Numbers of the order and of the line at the start of the run. The results keep them,
    /// because somebody can delete the orders later.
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
    /// One row for each case, item and site, also for an item without stock.
    pub item_stock: Vec<StockRow>,
    /// One row for each case and work center.
    pub centers: Vec<CenterRow>,
    /// One row for each case, item and site with stock, an order or a wait.
    pub item_checks: Vec<ItemCheckRow>,
    /// One row for each case, work center and week with waiting work or a stop.
    pub center_weeks: Vec<CenterWeekRow>,
    /// Late days of each case by reason and place.
    pub late_reasons: Vec<LateReasonRow>,
    /// The worst trial of each case and late sales line. Empty if the charts have no lines.
    pub late_lines: Vec<LateLineRow>,
    /// One row for each case and vendor with a purchase source.
    pub vendors: Vec<VendorRow>,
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

/// Usable units of one item at one site on every counted day of one case.
///
/// The lists of the values have the trials of the first day, then those of the second day.
/// The field names are the column names of `sim_item_daily`.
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
    /// The first counted day. The other days follow without a gap.
    pub first_day: NaiveDate,
    /// Counted length of each local day.
    pub seconds: Vec<u32>,
    /// Standard cost of one unit, not rounded.
    pub standard_cost: Decimal,
    /// Units in all demand pools, each multiplied by its seconds in stock.
    ///
    /// The average of a day, of a week or of the run is the sum of its values divided by its
    /// seconds. So a longer average has no error from rounded days.
    pub unit_seconds: Vec<Decimal>,
    /// Seconds without a usable unit.
    pub empty_seconds: Vec<u32>,
}

/// Seconds of work of one work center on every counted day of one case.
///
/// The lists have the order of [StockRow]. A reader calculates each percent from sums of
/// seconds and never from other percents. The field names are the column names of
/// `sim_center_daily`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CenterRow {
    /// The number of the policy, from 1.
    pub policy_number: u32,
    /// The number of the condition, from 1.
    pub condition_number: u32,
    /// The work center.
    pub work_center_id: ExtKey,
    /// The first counted day. The other days follow without a gap.
    pub first_day: NaiveDate,
    /// Open seconds of all its stations on each day, the same in every trial.
    pub open_seconds: Vec<u64>,
    /// Setup.
    pub setup_seconds: Vec<u64>,
    /// Production.
    pub run_seconds: Vec<u64>,
    /// Production without random run times, for all units that the operations worked on.
    ///
    /// Units that became scrap also count. An operation on several days gives each of them the
    /// same share of this time and of its run time.
    pub standard_seconds: Vec<Decimal>,
    /// Stops of its stations.
    pub stop_seconds: Vec<u64>,
    /// The part of the stops that no earlier work center has.
    ///
    /// Several work centers can share a station. The sum of this value over all work centers
    /// counts each stop once.
    pub stop_once_seconds: Vec<u64>,
}

/// Purchases from one vendor in one case, with one element for each trial.
///
/// The field names are the column names of `sim_vendor_result`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VendorRow {
    /// The number of the policy, from 1.
    pub policy_number: u32,
    /// The number of the condition, from 1.
    pub condition_number: u32,
    /// The vendor.
    pub vendor_id: ExtKey,
    /// Sold items that contain an item from this vendor, at any level. The first purchase
    /// source of the policy decides.
    pub sold_items: u32,
    /// Purchases placed on a counted day.
    pub orders: Vec<u32>,
    /// Purchases with a first receipt date on a counted day, also those that did not arrive.
    pub deliveries: Vec<u32>,
    /// Those of them that arrived by this date.
    pub on_time: Vec<u32>,
    /// Sum of the calendar days late. A missing delivery counts until the end of the counted
    /// days.
    pub late_days: Vec<u32>,
    /// Units received on counted days at the price of their source.
    pub purchase_value: Vec<Decimal>,
    /// This value minus the same units at the lowest price of a valid source.
    pub price_difference: Vec<Decimal>,
    /// Average stock of the bought items at standard cost. Several vendors of an item share
    /// it by the ordered units. Without an order, the first source of the policy has it.
    pub stock_value: Vec<Decimal>,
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
    /// The days of one item and site after those of the other.
    pub item_stock: Vec<StockValues>,
    /// The days of one work center after those of the other.
    pub centers: Vec<CenterValues>,
    /// One entry for each vendor.
    pub vendors: Vec<VendorValues>,
    /// Lowest usable units of each item and site in the counted days.
    pub lowest_stock: Vec<Decimal>,
}

/// Purchases from one vendor in one trial. The names are those of [VendorRow].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[expect(missing_docs, reason = "VendorRow explains the same names")]
pub struct VendorValues {
    pub orders: u32,
    pub deliveries: u32,
    pub on_time: u32,
    pub late_days: u32,
    pub purchase_value: Decimal,
    pub price_difference: Decimal,
    pub stock_value: Decimal,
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

/// Values of one item at one site on one day and trial. The names are those of [StockRow].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[expect(missing_docs, reason = "StockRow explains the same names")]
pub struct StockValues {
    pub unit_seconds: Decimal,
    pub empty_seconds: u32,
}

/// Seconds of one work center on one day and trial. The names are those of [CenterRow].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[expect(missing_docs, reason = "CenterRow explains the same names")]
pub struct CenterValues {
    pub setup_seconds: u64,
    pub run_seconds: u64,
    pub standard_seconds: Decimal,
    pub stop_seconds: u64,
    pub stop_once_seconds: u64,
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
    /// Each case with its sales.
    pub cases: Vec<(Case, &'a [OpenSale])>,
    /// Order and customer of each sales line.
    pub owners: &'a BTreeMap<ExtKey, SalesLineOwner>,
}

/// A counted day.
#[derive(Debug, Clone, Copy)]
struct Day {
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
    days: Vec<Day>,
    day_ends: Vec<SchedTime>,
    // Whether the trials record the days of the factory. False above the limits.
    has_days: bool,
    // Recorded sites, and the number of the site of each place of the basis.
    sites: Vec<ExtKey>,
    site_of: Vec<usize>,
    // Whether the trials record the sales lines. False above the limits.
    pub(crate) has_lines: bool,
    // Policies with the same sales share a template without trial values.
    lines: Vec<Arc<Vec<LineRow>>>,
    warnings: Vec<String>,
}

fn seconds(from: SchedTime, until: SchedTime) -> Result<u32, SimError> {
    u32::try_from(until.0 - from.0).map_err(|_| error::invalid_clock("a day has no length"))
}

impl StartData {
    pub(crate) fn case_chart_plan(&self, threads: usize) -> Result<ChartPlan, SimError> {
        // Two finished cases can wait in the queue and one can be in the writer.
        let count = self.cases.len().min(threads.saturating_add(3));
        if count == self.cases.len() {
            return self.chart_plan();
        }
        let missing = || error::invalid_start("each run needs a condition and a policy");
        let factory = &self.conditions.first().ok_or_else(missing)?.factory;
        let base = self.bases.first().ok_or_else(missing)?;
        // Conditions change quantities only. All cases have the same lines and owners.
        let sales = base.opening.sales.as_slice();
        let cases = self
            .cases
            .iter()
            .take(count)
            .map(|start| (start.case, sales))
            .collect();
        let input = ChartInput {
            clock: &factory.clock,
            basis: &self.basis,
            trials: self.settings.trials,
            cases,
            owners: &self.owners,
        };
        let plan = ChartPlan::build(&input, true)?;
        // Check changes one condition at a time. Keep only the common template.
        let whole = base.snapshot.whole_items();
        for condition in &self.settings.conditions {
            let changed =
                crate::conditions::chart_sales(sales, condition, &whole, self.settings.seed)?;
            if plan.has_lines
                && let std::borrow::Cow::Owned(rows) = changed
            {
                line_rows(&self.basis, &self.owners, &rows, plan.cases[0])?;
            }
        }
        Ok(plan)
    }
}

impl ChartPlan {
    pub(crate) fn counted_days(&self) -> usize {
        self.days.len()
    }

    /// Number of work center entries in one trial, including days without work.
    pub fn center_values(&self, centers: usize) -> usize {
        centers.saturating_mul(self.days.len())
    }

    /// Chooses the days, sites and sales lines within the limits, every item and every work
    /// center.
    ///
    /// Above a limit of the days, the sites or the sales lines, the plan has only a warning
    /// and never builds the rows.
    ///
    /// # Errors
    ///
    /// Returns invalid settings if the items and the work centers have more than
    /// [MAX_DAILY_VALUES] values, and invalid start data if a recorded sales line has no
    /// owner. Also fails if the clock does not contain the counted days or if a sum is too
    /// large.
    pub fn new(input: &ChartInput<'_>) -> Result<Self, SimError> {
        Self::build(input, false)
    }

    fn build(input: &ChartInput<'_>, streaming: bool) -> Result<Self, SimError> {
        let period = input.basis.period();
        let trials = usize::try_from(input.trials).unwrap_or(usize::MAX);
        let cases = input.cases.len();
        let mut plan = Self {
            cases: input.cases.iter().map(|(case, _)| *case).collect(),
            trials,
            period,
            days: Vec::new(),
            day_ends: Vec::new(),
            has_days: false,
            sites: Vec::new(),
            site_of: Vec::new(),
            has_lines: false,
            lines: vec![Arc::default(); cases],
            warnings: Vec::new(),
        };
        plan.cut(input.clock)?;
        check_values(input.basis, plan.days.len(), cases, trials, streaming)?;
        let scope = if streaming {
            format!(" For this limit, {cases} cases are in memory together.")
        } else {
            String::new()
        };

        // Count first. The rows of many cases need much memory.
        let rows = input.cases.iter().map(|(_, sales)| {
            let lines = counted(period, sales).map(|sale| &sale.line);
            lines.collect::<BTreeSet<_>>().len()
        });
        let rows = rows.sum::<usize>();
        let values = rows.saturating_mul(trials);
        if let Some(limit) = exceeded(rows, values, MAX_LINE_ROWS, MAX_LINE_VALUES) {
            plan.warnings.push(format!(
                "The charts have no single sales lines, because their results need {limit}.{scope}"
            ));
        } else {
            plan.has_lines = true;
            let mut templates = BTreeMap::new();
            for (slot, (case, sales)) in plan.lines.iter_mut().zip(&input.cases) {
                // Slice identity only controls reuse. It never determines row order.
                let key = (sales.as_ptr(), sales.len());
                let template = match templates.entry(key) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => entry.insert(Arc::new(line_rows(
                        input.basis,
                        input.owners,
                        sales,
                        *case,
                    )?)),
                };
                *slot = Arc::clone(template);
            }
        }

        let rows = plan.days.len().saturating_mul(cases);
        let values = rows.saturating_mul(trials);
        if let Some(limit) = exceeded(rows, values, MAX_DAY_ROWS, MAX_DAY_VALUES) {
            let days = if streaming {
                "their days"
            } else {
                "the days of all policies"
            };
            plan.warnings.push(format!(
                "The charts have no values by day or site, because {days} need {limit}.{scope}"
            ));
        } else {
            plan.has_days = true;
            plan.choose_sites(input.basis, &scope);
        }
        Ok(plan)
    }

    fn cut(&mut self, clock: &SimClock) -> Result<(), SimError> {
        let mut from = self.period.counted_from();
        let mut date = self.period.first_date();
        while date < self.period.end_date() {
            let next = date.succ_opt();
            let next = next.ok_or_else(|| error::outside_clock("the end of the run"))?;
            let until = clock.day(next)?.first_midnight_at;
            self.days.push(Day {
                date,
                seconds: seconds(from, until)?,
            });
            self.day_ends.push(until);
            (from, date) = (until, next);
        }
        Ok(())
    }

    /// Chooses every site with an item that has a standard cost, or none.
    fn choose_sites(&mut self, basis: &CostBasis, scope: &str) {
        let site = |place: &Place| place.node.site_location_id.clone();
        let sites: BTreeSet<_> = basis.places().iter().map(site).collect();
        let sites: Vec<_> = sites.into_iter().collect();
        let rows = self.days.len() * sites.len();
        let rows = rows.saturating_mul(self.cases.len());
        let values = rows.saturating_mul(self.trials);
        if let Some(limit) = exceeded(rows, values, MAX_SITE_ROWS, MAX_SITE_VALUES) {
            self.warnings.push(format!(
                "The charts have no values by site, because they need {limit}.{scope}"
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
        let rows = self.lines.iter().flat_map(|lines| lines.iter());
        rows.filter(|row| row.standard_cost.is_none())
            .map(|row| &row.sales_order_line_id)
            .collect()
    }

    /// Returns the end of each day that the trials record for the factory.
    pub(crate) fn day_ends(&self) -> &[SchedTime] {
        if self.has_days { &self.day_ends } else { &[] }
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
        self.take_rows_of(|_| basis)
    }

    /// Does the same if the cases have different open hours.
    ///
    /// The function gets the position of a case and returns its costs.
    pub(crate) fn take_rows_of<'b>(
        &mut self,
        basis: impl Fn(usize) -> &'b CostBasis,
    ) -> Vec<Charts> {
        let lines = std::mem::take(&mut self.lines);
        assert_eq!(
            lines.len(),
            self.cases.len(),
            "the rows of the charts can leave the plan only once"
        );
        let lines = lines.into_iter().zip(&self.cases).enumerate();
        lines
            .map(|(index, (lines, case))| {
                self.rows(basis(index), *case, Arc::unwrap_or_clone(lines))
            })
            .collect()
    }

    pub(crate) fn case_rows(
        &self,
        index: usize,
        data: &StartData,
        start: &CaseStart,
    ) -> Result<Charts, SimError> {
        let lines = if self.cases.len() == data.cases.len() {
            (*self.lines[index]).clone()
        } else if self.has_lines
            && data.settings.conditions[start.case.condition]
                .sales_qty
                .is_some()
        {
            let base = &data.bases[0];
            let sales = crate::conditions::chart_sales(
                &base.opening.sales,
                &data.settings.conditions[start.case.condition],
                &base.snapshot.whole_items(),
                data.settings.seed,
            )?;
            line_rows(&data.basis, &data.owners, &sales, start.case)?
        } else {
            (*self.lines[0]).clone()
        };
        Ok(self.rows(data.basis_of(start), start.case, lines))
    }

    fn rows(&self, basis: &CostBasis, case: Case, mut lines: Vec<LineRow>) -> Charts {
        let (policy_number, condition_number) = case.numbers();
        let empty = || vec![Decimal::ZERO; self.trials];
        let values = self.days.len() * self.trials;
        let days = self.days.iter().filter(|_| self.has_days);
        let days = days.map(|day| DayRow {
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
        let zero = || vec![0; values];
        let centers = self.days.first().into_iter().flat_map(|first| {
            basis.work_centers().iter().map(move |center| CenterRow {
                policy_number,
                condition_number,
                work_center_id: center.id.clone(),
                first_day: first.date,
                open_seconds: self.open_seconds(center),
                setup_seconds: zero(),
                run_seconds: zero(),
                standard_seconds: vec![Decimal::ZERO; values],
                stop_seconds: zero(),
                stop_once_seconds: zero(),
            })
        });
        let counts = || vec![0; self.trials];
        let vendors = basis.vendors().vendors().iter().map(|id| VendorRow {
            policy_number,
            condition_number,
            vendor_id: id.clone(),
            sold_items: 0,
            orders: counts(),
            deliveries: counts(),
            on_time: counts(),
            late_days: counts(),
            purchase_value: empty(),
            price_difference: empty(),
            stock_value: empty(),
        });
        for line in &mut lines {
            line.policy_number = policy_number;
            line.condition_number = condition_number;
            line.results = vec![LineResult::Shipped { days_late: 0 }; self.trials];
        }
        let item_stock = self.days.first().into_iter().flat_map(|first| {
            basis.places().iter().map(move |place| StockRow {
                policy_number,
                condition_number,
                item_id: place.node.item_id.clone(),
                site_location_id: place.node.site_location_id.clone(),
                first_day: first.date,
                seconds: self.days.iter().map(|day| day.seconds).collect(),
                standard_cost: place.standard,
                unit_seconds: vec![Decimal::ZERO; values],
                empty_seconds: vec![0; values],
            })
        });
        Charts {
            days: days.collect(),
            site_days: site_days.collect(),
            lines,
            item_stock: item_stock.collect(),
            centers: centers.collect(),
            item_checks: Vec::new(),
            center_weeks: Vec::new(),
            late_reasons: Vec::new(),
            late_lines: Vec::new(),
            vendors: vendors.collect(),
        }
    }

    fn open_seconds(&self, center: &WorkCenter) -> Vec<u64> {
        let mut days = vec![0; self.days.len()];
        for span in &center.open {
            for (day, seconds) in self.by_day(*span) {
                days[day] += seconds;
            }
        }
        days
    }

    /// Cuts the counted part of an interval at each midnight.
    ///
    /// Returns the number of each day with its seconds.
    fn by_day(&self, span: TimeInterval) -> impl Iterator<Item = (usize, u64)> {
        let mut from = span.start_at.max(self.period.counted_from());
        let first = self.day_ends.partition_point(|end| *end <= from);
        let ends = self.day_ends.iter().enumerate().skip(first);
        ends.map_while(move |(day, end)| {
            let until = span.end_at.min(*end);
            let seconds = (from < until).then(|| until.0.abs_diff(from.0))?;
            from = until;
            Some((day, seconds))
        })
    }
}

/// Refuses a run whose daily values of items and work centers are too many to hold in memory.
fn check_values(
    basis: &CostBasis,
    days: usize,
    cases: usize,
    trials: usize,
    streaming: bool,
) -> Result<(), SimError> {
    let (items, centers) = (basis.places().len(), basis.work_centers().len());
    let factors = [items + centers, days, cases, trials];
    let values = factors.into_iter().fold(1, usize::saturating_mul);
    if values <= MAX_DAILY_VALUES {
        return Ok(());
    }
    let advice = if streaming {
        "The case count includes only cases in memory together. Reduce the threads, trials or days."
    } else {
        "Reduce the trials, the days, the policies or the conditions."
    };
    // The path names the value that can correct the fault.
    let field = if trials > 1 { "trials" } else { "days" };
    Err(error::invalid_settings(vec![SettingFault {
        code: FaultCode::TooManyValues,
        field: field.to_owned(),
        message: format!(
            "gives ({items} items at sites + {centers} work centers) * {days} days * {cases} cases * {trials} trials = {values} daily values. The limit is {MAX_DAILY_VALUES}. {advice}"
        ),
    }]))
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
    basis: &CostBasis,
    owners: &BTreeMap<ExtKey, SalesLineOwner>,
    sales: &[OpenSale],
    case: Case,
) -> Result<Vec<LineRow>, SimError> {
    let (policy_number, condition_number) = case.numbers();
    let mut rows = BTreeMap::<&ExtKey, LineRow>::new();
    for sale in counted(basis.period(), sales) {
        match rows.entry(&sale.line) {
            Entry::Occupied(mut row) => {
                let row = row.get_mut();
                row.need_date = row.need_date.min(sale.need_date);
                row.quantity = add(row.quantity, sale.quantity)?;
            }
            Entry::Vacant(place) => {
                let owner = owners.get(&sale.line).ok_or_else(|| {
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
                self.item_stock.iter().map(|row| row.seconds.len()).sum(),
                self.centers.iter().map(|row| row.open_seconds.len()).sum(),
                self.vendors.len()
            ),
            (
                values.days.len(),
                values.site_days.len(),
                values.lines.len(),
                values.item_stock.len(),
                values.centers.len(),
                values.vendors.len()
            ),
            "trial {} recorded other days, sites, lines, items, work centers or vendors than the plan",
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
        for (row, values) in self.vendors.iter_mut().zip(values.vendors) {
            row.orders[trial] = values.orders;
            row.deliveries[trial] = values.deliveries;
            row.on_time[trial] = values.on_time;
            row.late_days[trial] = values.late_days;
            row.purchase_value[trial] = values.purchase_value;
            row.price_difference[trial] = values.price_difference;
            row.stock_value[trial] = values.stock_value;
        }
        self.record_centers(trial, values.centers);
        let mut values = values.item_stock.into_iter();
        for row in &mut self.item_stock {
            let days = row.seconds.len();
            let trials = row.unit_seconds.len() / days;
            for (day, values) in values.by_ref().take(days).enumerate() {
                // The column has no fixed scale, so equal values must look equal there.
                row.unit_seconds[day * trials + trial] = values.unit_seconds.normalize();
                row.empty_seconds[day * trials + trial] = values.empty_seconds;
            }
        }
    }

    /// Writes the seconds of the work centers into the place of their trial.
    fn record_centers(&mut self, trial: usize, values: Vec<CenterValues>) {
        let mut values = values.into_iter();
        for row in &mut self.centers {
            let days = row.open_seconds.len();
            let trials = row.run_seconds.len() / days;
            for (day, values) in values.by_ref().take(days).enumerate() {
                let place = day * trials + trial;
                row.setup_seconds[place] = values.setup_seconds;
                row.run_seconds[place] = values.run_seconds;
                row.standard_seconds[place] = round_stored(values.standard_seconds).normalize();
                row.stop_seconds[place] = values.stop_seconds;
                row.stop_once_seconds[place] = values.stop_once_seconds;
            }
        }
    }

    /// Adds the rows of the next case.
    pub(crate) fn append(&mut self, mut other: Self) {
        self.days.append(&mut other.days);
        self.site_days.append(&mut other.site_days);
        self.lines.append(&mut other.lines);
        self.item_stock.append(&mut other.item_stock);
        self.centers.append(&mut other.centers);
        self.item_checks.append(&mut other.item_checks);
        self.center_weeks.append(&mut other.center_weeks);
        self.late_reasons.append(&mut other.late_reasons);
        self.late_lines.append(&mut other.late_lines);
        self.vendors.append(&mut other.vendors);
    }
}

/// The last change of a value, and the day that contains it.
#[derive(Debug, Clone, Copy)]
struct Cursor {
    since: SchedTime,
    day: usize,
}

impl Cursor {
    const START: Self = Self {
        since: SchedTime(0),
        day: 0,
    };

    /// Cuts the counted time since the last change at the end of each day.
    ///
    /// `add` gets the number of the day and the seconds.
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
            && let Some(end) = ends.get(self.day)
        {
            let until = now.min(*end);
            add(self.day, seconds(from, until)?)?;
            if until == *end {
                self.day += 1;
            }
            from = until;
        }
        Ok(())
    }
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
    // One entry for each place of the basis.
    items: Vec<Cursor>,
    // The days of one place after those of the other.
    stock: Vec<StockValues>,
    // The lowest units of each place. Absent before the counted days.
    lowest: Vec<Option<Decimal>>,
    // The days of one work center of the basis after those of the other.
    centers: Vec<CenterValues>,
    sites: Vec<SiteTrack>,
}

impl<'a> Recorder<'a> {
    pub(crate) fn new(plan: &'a ChartPlan, basis: &CostBasis) -> Self {
        let places = basis.places().len();
        let centers = basis.work_centers().len();
        let site = |_: &ExtKey| SiteTrack {
            cursor: Cursor::START,
            value: Decimal::ZERO,
            days: vec![SiteDayValues::default(); plan.days.len()],
        };
        Self {
            plan,
            items: vec![Cursor::START; places],
            stock: vec![StockValues::default(); places * plan.days.len()],
            lowest: vec![None; places],
            centers: vec![CenterValues::default(); centers * plan.days.len()],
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
        self.count_item(place, units, now)?;
        if let Some(site) = self.plan.site_of.get(place) {
            self.count_site(*site, now)?;
            let value = &mut self.sites[*site].value;
            *value = add(*value, change)?;
        }
        Ok(())
    }

    fn count_item(&mut self, place: usize, units: Decimal, now: SchedTime) -> Result<(), SimError> {
        let days = self.plan.days.len();
        let days = &mut self.stock[place * days..][..days];
        let from = self.plan.period.counted_from();
        let lowest = &mut self.lowest[place];
        self.items[place].move_to(now, from, &self.plan.day_ends, |day, seconds| {
            *lowest = Some(lowest.map_or(units, |known| known.min(units)));
            let day = &mut days[day];
            if units.is_zero() {
                day.empty_seconds += seconds;
            } else {
                day.unit_seconds = plus(day.unit_seconds, times(units, seconds.into())?)?;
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

    /// Adds the counted seconds of an operation to the days of its work center.
    pub(crate) fn work(&mut self, center: usize, run: &OperationRun) -> Result<(), SimError> {
        let first = center * self.plan.days.len();
        for WorkSegment { phase, interval } in &run.segments {
            for (day, seconds) in self.plan.by_day(*interval) {
                let day = &mut self.centers[first + day];
                match phase {
                    BookingPhase::Setup => day.setup_seconds += seconds,
                    BookingPhase::Run => {
                        day.run_seconds += seconds;
                        // Multiply first, so equal times give an exact number.
                        let share = times(run.standard_run_s.into(), seconds.into())?;
                        let share = per(share, run.run_s.into())?;
                        day.standard_seconds = plus(day.standard_seconds, share)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Adds a repair to the days of all work centers that use the station.
    pub(crate) fn stop(&mut self, centers: &[usize], repair: TimeInterval) {
        let first = centers.iter().min();
        for (day, seconds) in self.plan.by_day(repair) {
            for center in centers {
                let day = &mut self.centers[center * self.plan.days.len() + day];
                day.stop_seconds += seconds;
                if Some(center) == first {
                    day.stop_once_seconds += seconds;
                }
            }
        }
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

    pub(crate) fn supply_date(&self, now: SchedTime, made: bool) -> NaiveDate {
        let day = self
            .plan
            .day_ends
            .partition_point(|end| *end < now || (!made && *end == now));
        self.plan.days[day].date
    }

    pub(crate) fn cost<const N: usize>(
        &self,
        rows: &mut Option<Vec<[Decimal; N]>>,
        place: usize,
        now: SchedTime,
        values: [Decimal; N],
    ) {
        let Some(days) = rows else { return };
        let day = self.plan.day_ends.partition_point(|end| *end < now);
        let index = self.plan.site_of[place] * self.plan.days.len() + day;
        for (sum, value) in days[index].iter_mut().zip(values) {
            let Some(next) = sum.checked_add(value) else {
                *rows = None;
                return;
            };
            *sum = next;
        }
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
        for place in 0..self.items.len() {
            self.count_item(place, units(place), end_at)?;
        }
        for site in 0..plan.sites.len() {
            self.count_site(site, end_at)?;
        }
        let average = |area: Decimal, seconds: u32| {
            if seconds == 0 {
                Ok(Decimal::ZERO)
            } else {
                per(area, seconds.into()).map(round_stored)
            }
        };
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
            item_stock: self.stock,
            centers: self.centers,
            vendors: Vec::new(),
            lowest_stock: self
                .lowest
                .into_iter()
                .map(Option::unwrap_or_default)
                .collect(),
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

//! Fast lookups of routes, stations and BOM lines for the planner inputs.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::Arc;

use chrono::NaiveDate;
use mrp_core::{ExtKey, PoolNodeKey, SourceType};
use rust_decimal::Decimal;
use sched_core::keys::quantity_text;
use sched_core::{
    Resource, ResourceSelector, RunDuration, SchedOperation, SchedTime, SiteWorkingDay,
    TimeInterval, project, run_s,
};

use crate::engine::PartUse;
use crate::input::{FactoryData, PlanningInputs};
use crate::stock::multiply;
use crate::world::{Job, OperationStatus};
use crate::{SimError, error};

/// Returns the operations of a job without the work of those that its units pass.
///
/// As in the scheduler of the database, the passive times are those of the operations with
/// work: the time after one of them and the time before the next one.
pub(crate) fn job_route<'a>(route: &'a [SchedOperation], job: &Job) -> Cow<'a, [SchedOperation]> {
    let passed: Vec<_> = job.operations.iter().map(|row| row.is_passed()).collect();
    if !passed.contains(&true) {
        return Cow::Borrowed(route);
    }
    let mut route = route.to_vec();
    let mut after = None;
    for (step, pass) in route.iter_mut().zip(&passed) {
        if *pass {
            step.base_setup_s = 0;
            step.run_duration = RunDuration::FixedSeconds(0);
            step.queue_s = 0;
            (step.move_s, step.wait_s) = after.unwrap_or_default();
        } else {
            if after.is_none() {
                step.queue_s = 0;
            }
            after = Some((step.move_s, step.wait_s));
        }
    }
    // Only the last of these operations in a row keeps the passive time.
    for index in 1..route.len().min(passed.len()) {
        if passed[index] {
            (route[index - 1].move_s, route[index - 1].wait_s) = (0, 0);
        }
    }
    Cow::Owned(route)
}

/// Returns the passive seconds before an operation. Absent if the sum is too large.
pub(crate) fn lag_s(route: &[SchedOperation], operation: usize) -> Option<u64> {
    let before = operation
        .checked_sub(1)
        .and_then(|before| route.get(before));
    let (after, to) = (
        before?.move_s.checked_add(before?.wait_s)?,
        route.get(operation)?,
    );
    after.checked_add(to.queue_s)
}

// Seconds of a tenth of an hour.
const TENTH_S: u64 = 360;

fn hours_text(tenths: u64) -> String {
    let hours = quantity_text(Decimal::from(tenths) / Decimal::TEN);
    let unit = if hours == "1" { "hour" } else { "hours" };
    format!("{hours} {unit}")
}

/// An order in a message for the planner.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OrderText<'a> {
    /// Sort key in the scheduler.
    key: &'a str,
    name: &'static str,
    item: &'a str,
    site: &'a str,
    quantity: Decimal,
    receipt_date: NaiveDate,
}

impl fmt::Display for OrderText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the {} for {} of item {} at site {}, planned for {},",
            self.name,
            quantity_text(self.quantity),
            self.item,
            self.site,
            self.receipt_date
        )
    }
}

/// A BOM line behind one step of a path.
#[derive(Debug, Clone, Copy)]
struct Part<'a> {
    line: &'a ExtKey,
    item: &'a str,
    site: &'a str,
    /// Base units of the part for one stock unit of the parent.
    quantity: Decimal,
    /// Share of the component that survives use.
    yield_factor: Decimal,
    variable: bool,
}

/// Routes, stations and BOM lines by their identifiers.
///
/// Nothing reads these maps in order.
#[derive(Debug)]
pub(crate) struct Shop<'a> {
    factory: &'a FactoryData,
    routes: HashMap<&'a str, &'a [SchedOperation]>,
    calendars: HashMap<&'a str, &'a [TimeInterval]>,
    resources: HashMap<&'a str, &'a Resource>,
    groups: HashMap<&'a str, &'a [sched_core::ExtKey]>,
    working_days: HashMap<&'a str, &'a [SiteWorkingDay]>,
    // By the text of a path.
    parts: HashMap<&'a str, Part<'a>>,
    // Base units of one stock unit, by make source and by item and site.
    source_rates: HashMap<&'a str, Decimal>,
    item_rates: HashMap<(&'a str, &'a str), Decimal>,
}

impl<'a> Shop<'a> {
    pub(crate) fn new(
        factory: &'a FactoryData,
        inputs: &'a PlanningInputs,
    ) -> Result<Self, SimError> {
        let schedule = &factory.schedule;
        let mut parts = HashMap::new();
        for bom in &inputs.snapshot.boms {
            for line in &bom.components {
                let id = &line.bom_operation_line_id;
                let route = factory.routes.lines.get(id).ok_or_else(|| {
                    error::invalid_start(format!("BOM line {} has no route", id.0))
                })?;
                let key = if route.durable_key.is_empty() {
                    id.0.as_str()
                } else {
                    &*route.durable_key
                };
                let part = Part {
                    line: id,
                    item: line.component_item_id.0.as_str(),
                    site: bom.site_location_id.0.as_str(),
                    quantity: multiply(line.quantity_per_unit, line.comp_rate)?,
                    variable: line.variable_consumption,
                    yield_factor: factory
                        .component_yields
                        .get(id)
                        .copied()
                        .unwrap_or(line.component_yield_pct)
                        / Decimal::ONE_HUNDRED,
                };
                if parts.insert(key, part).is_some() {
                    return Err(error::invalid_start(format!(
                        "BOM line {key} appears twice"
                    )));
                }
            }
        }
        let mut source_rates = HashMap::new();
        let mut item_rates = HashMap::new();
        for source in &inputs.snapshot.sources {
            if source.source_type == SourceType::Make
                && let Some(rate) = source.parent_stock_rate
            {
                // The stock unit belongs to the item, so all its sources have one rate.
                let item = source.item_id.0.as_str();
                item_rates.insert((item, source.site_location_id.0.as_str()), rate);
                source_rates.insert(source.id.0.as_str(), rate);
            }
        }
        Ok(Self {
            factory,
            routes: schedule
                .operations
                .iter()
                .map(|(id, route)| (id.0.as_str(), route.as_slice()))
                .collect(),
            calendars: schedule
                .calendars
                .iter()
                .map(|row| (row.calendar_id.0.as_str(), row.intervals.as_slice()))
                .collect(),
            resources: schedule
                .resources
                .iter()
                .map(|row| (row.id.0.as_str(), row))
                .collect(),
            groups: schedule
                .resource_groups
                .iter()
                .map(|row| (row.id.0.as_str(), row.member_resource_ids.as_slice()))
                .collect(),
            working_days: schedule
                .site_day_tables
                .iter()
                .map(|table| (table.id.0.as_str(), table.working_days.as_slice()))
                .collect(),
            parts,
            source_rates,
            item_rates,
        })
    }

    /// Returns the operations of a BOM revision for one unit.
    pub(crate) fn route(&self, revision: &ExtKey) -> Result<&'a [SchedOperation], SimError> {
        let route = self.routes.get(revision.0.as_str()).copied();
        route
            .ok_or_else(|| error::invalid_plan(format!("BOM revision {} has no route", revision.0)))
    }

    /// Returns one operation of a BOM revision.
    pub(crate) fn step(
        &self,
        revision: &ExtKey,
        operation: usize,
    ) -> Result<&'a SchedOperation, SimError> {
        self.route(revision)?.get(operation).ok_or_else(|| {
            error::invalid_plan(format!(
                "BOM revision {} has no operation at position {operation}",
                revision.0
            ))
        })
    }

    /// Returns the working days of a site in seconds of the run.
    pub(crate) fn working_days(&self, site: &ExtKey) -> Result<&'a [SiteWorkingDay], SimError> {
        let days = self.working_days.get(site.0.as_str()).copied();
        days.ok_or_else(|| error::invalid_start(format!("site {} has no working days", site.0)))
    }

    /// Returns the identifier of the BOM line with this text in a path.
    pub(crate) fn line_id(&self, key: &str) -> Option<&'a ExtKey> {
        self.parts.get(key).map(|part| part.line)
    }

    /// Returns the units of a part for one started unit of a make source.
    pub(crate) fn part_use(&self, source: &ExtKey, path: &[Arc<str>]) -> Result<PartUse, SimError> {
        let unknown = || error::invalid_plan(format!("the BOM has no part {path:?}"));
        let rate = self.source_rates.get(source.0.as_str());
        let mut denominator = *rate.ok_or_else(unknown)?;
        let (mut numerator, mut yield_factor) = (Decimal::ONE, Decimal::ONE);
        for (index, key) in path.iter().enumerate() {
            let part = self.parts.get(&**key).ok_or_else(unknown)?;
            numerator = multiply(numerator, part.quantity)?;
            yield_factor = multiply(yield_factor, part.yield_factor)?;
            if index + 1 < path.len() {
                // The part is a phantom, and its own lines follow.
                let rate = self.item_rates.get(&(part.item, part.site));
                denominator = multiply(denominator, *rate.ok_or_else(unknown)?)?;
            }
        }
        Ok(PartUse {
            numerator,
            denominator,
            variable: path
                .last()
                .and_then(|key| self.parts.get(&**key))
                .is_some_and(|p| p.variable),
            yield_factor,
        })
    }

    // Every station that the first requirement of an operation can use.
    fn stations<'s>(&'s self, step: &'s SchedOperation) -> impl Iterator<Item = &'a Resource> + 's {
        let primary = step.requirements.iter().find(|row| row.is_primary);
        let ids = match primary.map(|row| &row.selector) {
            Some(ResourceSelector::Specific(id)) => std::slice::from_ref(id),
            Some(ResourceSelector::Group { group_id, .. }) => self
                .groups
                .get(group_id.0.as_str())
                .copied()
                .unwrap_or_default(),
            None => &[],
        };
        ids.iter()
            .filter_map(|id| self.resources.get(id.0.as_str()).copied())
    }

    /// Checks that some station can do an operation from now on.
    ///
    /// The scheduler leaves out work that fits no shift until the end of the
    /// clock. MRP would wait for its order without end and plan no other one.
    /// The seconds must also fit the numbers of a stored schedule. A scheduling
    /// run on the database keeps an order with longer work out of its schedule.
    pub(crate) fn check_run(
        &self,
        order: &OrderText<'_>,
        step: &SchedOperation,
        now: SchedTime,
    ) -> Result<(), SimError> {
        let key = order.key;
        let mut fits = false;
        let mut shortest = None;
        for station in self.stations(step) {
            let seconds = run_s(key, step, station.efficiency_factor)?;
            if i32::try_from(seconds).is_err() {
                return Err(error::invalid_plan(format!(
                    "operation {} of {order} needs {seconds} seconds, and {} is the limit",
                    step.durable_key,
                    i32::MAX
                )));
            }
            fits = fits || project(self.calendar(station), step, seconds, now).is_some();
            shortest = Some(shortest.map_or(seconds, |known: u64| known.min(seconds)));
        }
        if fits {
            return Ok(());
        }
        if let Some(text) = self.too_few_hours(order, step, now)? {
            return Err(error::invalid_plan(text));
        }
        let work = shortest.map_or_else(
            || "has no station".to_owned(),
            |run_s| {
                format!(
                    "needs {} seconds of setup and {run_s} seconds of run, but no shift of its \
                     stations is long enough from now on",
                    step.base_setup_s
                )
            },
        );
        Err(error::invalid_plan(format!(
            "operation {} of {order} {work}",
            step.durable_key
        )))
    }

    // Describes work for which all shifts together are too short on every station.
    //
    // Returns nothing if some station has enough hours, or if a part of the work that
    // must not pause is longer than each shift. More shifts of this length do not help then.
    fn too_few_hours(
        &self,
        order: &OrderText<'_>,
        step: &SchedOperation,
        now: SchedTime,
    ) -> Result<Option<String>, SimError> {
        let mut stations = Vec::new();
        for station in self.stations(step) {
            let calendar = self.calendar(station);
            let run_s = run_s(order.key, step, station.efficiency_factor)?;
            let fits_alone = |setup_s, run_s| {
                let mut part = step.clone();
                part.base_setup_s = setup_s;
                project(calendar, &part, run_s, now).is_some()
            };
            let needed = step.base_setup_s.saturating_add(run_s);
            let open = calendar
                .iter()
                .map(|shift| shift.end_at.0.saturating_sub(shift.start_at.0.max(now.0)))
                .filter_map(|seconds| u64::try_from(seconds).ok())
                .fold(0, u64::saturating_add);
            if open >= needed
                || !step.setup_interruptible && !fits_alone(step.base_setup_s, 0)
                || !step.run_interruptible && !fits_alone(0, run_s)
            {
                return Ok(None);
            }
            stations.push((needed - open, &station.durable_key, needed, open));
        }
        // The station that comes closest stands for all of them.
        let others = match stations.len() {
            0 | 1 => String::new(),
            2 => ", and its other station has too few hours too".to_owned(),
            count => format!(
                ", and its other {} stations have too few hours too",
                count - 1
            ),
        };
        let Some((_, station, needed, open)) = stations.into_iter().min() else {
            return Ok(None);
        };
        let clock = &self.factory.clock;
        let last = SchedTime(clock.end_at().0 - 1);
        Ok(Some(format!(
            "operation {} of {order} needs {}, but station {station} has {} of shifts \
             from {} until the calendars end on {}{others}",
            step.durable_key,
            hours_text(needed.div_ceil(TENTH_S)),
            hours_text(open / TENTH_S),
            clock.date_at(now)?,
            clock.date_at(last)?,
        )))
    }

    /// Describes an order for the messages of [Self::check_run].
    pub(crate) fn order_text<'o>(
        &'o self,
        key: &'o str,
        name: &'static str,
        node: &'o PoolNodeKey,
        quantity: Decimal,
        receipt_date: NaiveDate,
    ) -> OrderText<'o> {
        let names = &self.factory.names;
        let text = |names: &'o BTreeMap<ExtKey, String>, id: &'o ExtKey| {
            names.get(id).map_or(id.0.as_str(), String::as_str)
        };
        OrderText {
            key,
            name,
            item: text(&names.items, &node.item_id),
            site: text(&names.sites, &node.site_location_id),
            quantity,
            receipt_date,
        }
    }

    fn calendar(&self, station: &Resource) -> &'a [TimeInterval] {
        let calendar = self.calendars.get(station.calendar_id.0.as_str());
        calendar.copied().unwrap_or_default()
    }

    /// Returns the first instant at which an operation can follow the one before it.
    ///
    /// Returns nothing for the first operation and while the one before it waits.
    pub(crate) fn after_predecessor(
        &self,
        job: &Job,
        operation: usize,
    ) -> Result<Option<SchedTime>, SimError> {
        let Some(before) = operation.checked_sub(1) else {
            return Ok(None);
        };
        match &job.operations[before].status {
            OperationStatus::Waiting => Ok(None),
            OperationStatus::Running(run) | OperationStatus::Done(run) => {
                self.after(job, operation, run.end_at).map(Some)
            }
        }
    }

    // Adds the passive time between two operations.
    fn after(&self, job: &Job, operation: usize, end: SchedTime) -> Result<SchedTime, SimError> {
        let route = job_route(self.route(&job.bom_revision_id)?, job);
        lag_s(&route, operation)
            .and_then(|lag| end.0.checked_add_unsigned(lag))
            .map(SchedTime)
            .ok_or_else(|| error::outside_clock(format!("operation {operation} of a job")))
    }

    /// Returns the end of a job if its open work starts now on free stations with all parts.
    ///
    /// Work that finds no open time ends with the clock.
    pub(crate) fn earliest_end(&self, job: &Job, now: SchedTime) -> Result<SchedTime, SimError> {
        let mut end = now;
        let route = job_route(self.route(&job.bom_revision_id)?, job);
        for (index, operation) in job.operations.iter().enumerate() {
            end = match &operation.status {
                OperationStatus::Running(run) | OperationStatus::Done(run) => run.end_at,
                OperationStatus::Waiting => {
                    let start = if index == 0 {
                        now
                    } else {
                        self.after(job, index, end)?.max(now)
                    };
                    // The route has a step for each operation of the job.
                    let mut step = match route.get(index) {
                        Some(step) => step.clone(),
                        None => self.step(&job.bom_revision_id, index)?.clone(),
                    };
                    step.remaining_qty = job.step(index).open;
                    self.first_end(&step, start)?
                }
            };
        }
        Ok(end.max(now).min(self.factory.clock.end_at()))
    }

    fn first_end(&self, step: &SchedOperation, start: SchedTime) -> Result<SchedTime, SimError> {
        let mut first = self.factory.clock.end_at();
        for station in self.stations(step) {
            let run_s = run_s("job", step, station.efficiency_factor)?;
            if let Some(window) = project(self.calendar(station), step, run_s, start) {
                first = first.min(window.end_at);
            }
        }
        Ok(first)
    }
}

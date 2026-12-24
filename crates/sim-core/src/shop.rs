//! Fast lookups of routes, stations and BOM lines for the planner inputs.

use std::collections::HashMap;

use mrp_core::{ExtKey, SourceType};
use rust_decimal::Decimal;
use sched_core::{
    Resource, ResourceSelector, SchedOperation, SchedTime, SiteWorkingDay, TimeInterval, project,
    run_s,
};

use crate::input::{FactoryData, PlanningInputs};
use crate::stock::multiply;
use crate::world::{Job, JobLine, OperationStatus};
use crate::{SimError, error};

/// A BOM line behind one step of a path.
#[derive(Debug, Clone, Copy)]
struct Part<'a> {
    line: &'a ExtKey,
    item: &'a str,
    site: &'a str,
    /// Base units of the part for one stock unit of the parent.
    quantity: Decimal,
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

    /// Returns the units of a part for one started unit as a numerator and a denominator.
    pub(crate) fn part_use(
        &self,
        job: &Job,
        line: &JobLine,
    ) -> Result<(Decimal, Decimal), SimError> {
        let unknown = || error::invalid_plan(format!("the BOM has no part {:?}", line.path));
        let rate = self.source_rates.get(job.item_source_id.0.as_str());
        let mut denominator = *rate.ok_or_else(unknown)?;
        let mut numerator = Decimal::ONE;
        for (index, key) in line.path.iter().enumerate() {
            let part = self.parts.get(&**key).ok_or_else(unknown)?;
            numerator = multiply(numerator, part.quantity)?;
            if index + 1 < line.path.len() {
                // The part is a phantom, and its own lines follow.
                let rate = self.item_rates.get(&(part.item, part.site));
                denominator = multiply(denominator, *rate.ok_or_else(unknown)?)?;
            }
        }
        Ok((numerator, denominator))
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
        order: &str,
        step: &SchedOperation,
        now: SchedTime,
    ) -> Result<(), SimError> {
        let mut fits = false;
        let mut shortest = None;
        for station in self.stations(step) {
            let seconds = run_s(order, step, station.efficiency_factor)?;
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
        let from = self.step(&job.bom_revision_id, operation - 1)?;
        let to = self.step(&job.bom_revision_id, operation)?;
        [from.move_s, from.wait_s, to.queue_s]
            .into_iter()
            .try_fold(end.0, i64::checked_add_unsigned)
            .map(SchedTime)
            .ok_or_else(|| error::outside_clock(format!("operation {operation} of a job")))
    }

    /// Returns the end of a job if its open work starts now on free stations with all parts.
    ///
    /// Work that finds no open time ends with the clock.
    pub(crate) fn earliest_end(&self, job: &Job, now: SchedTime) -> Result<SchedTime, SimError> {
        let mut end = now;
        for (index, operation) in job.operations.iter().enumerate() {
            end = match &operation.status {
                OperationStatus::Running(run) | OperationStatus::Done(run) => run.end_at,
                OperationStatus::Waiting => {
                    let start = if index == 0 {
                        now
                    } else {
                        self.after(job, index, end)?.max(now)
                    };
                    let mut step = self.step(&job.bom_revision_id, index)?.clone();
                    step.remaining_qty = job.start_qty;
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

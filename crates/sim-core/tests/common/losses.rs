//! Losses of chosen units, and what the jobs of a run made and took.

use mrp_core::PoolNodeKey;
use rust_decimal::Decimal;
use sched_core::{RunDuration, SchedOperation, SchedTime};
use sim_core::engine::{Loss, RandomEvents};
use sim_core::random::Trial;
use sim_core::settings::Events;
use sim_core::world::Job;

use super::{Run, step, units};

/// Events that lose only these units: item, number of the job, operation from zero, units.
pub fn losing(rows: &[(&PoolNodeKey, u32, usize, i64)], events: &Events) -> RandomEvents {
    let losses = rows.iter().map(|(node, job, operation, lost)| Loss {
        item: format!("number {}", node.item_id.0),
        site: format!("number {}", node.site_location_id.0),
        job: *job,
        operation: *operation,
        units: units(*lost),
    });
    let trial = Trial { seed: 1, number: 1 };
    let events = RandomEvents::new(trial, events).unwrap();
    events.with_losses(losses.collect())
}

/// An operation that makes some units in an hour.
pub fn rate(line_number: i32, station: &str, per_hour: i64) -> SchedOperation {
    let mut step = step(line_number, station, 0, 0);
    step.run_duration = RunDuration::RatePerHour(units(per_hour));
    step
}

/// Finished jobs of an item with their good units.
pub fn finished<'a>(run: &'a Run, node: &PoolNodeKey) -> Vec<(&'a Job, Decimal)> {
    let rows = run.log.finished.iter();
    let rows = rows.filter(|(_, _, job, _)| *job.node == *node);
    rows.map(|(_, _, job, good)| (job, *good)).collect()
}

/// Units of a part that the jobs of the run took, with the time.
pub fn taken(run: &Run, part: &PoolNodeKey) -> Vec<(SchedTime, Decimal)> {
    let rows = run.log.taken.iter().flat_map(|(at, _, parts)| {
        let parts = parts.iter().filter(|(node, _)| node == part);
        parts.map(|(_, quantity)| (*at, *quantity))
    });
    rows.collect()
}

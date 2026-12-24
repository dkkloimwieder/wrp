//! Assignments of a plan as the material rows of the scheduler.
//!
//! [plain_rows] gives the rows that a scheduling run reads from the stored
//! plan. [with_exact_times] then puts in the times that only the factory
//! knows. It changes each row alone, because the scheduler keeps only the
//! latest time of all parts of an operation.

use mrp_core::{
    CompactPlanningResult, DemandRef, OrderType, PlannedOrderId, PoolNodeKey, RequirementView,
};
use rust_decimal::Decimal;
use sched_core::material::{Consumer, MaterialRow, Supply};
use sched_core::{OrderRef, SchedTime, TransferRef};

use crate::assign::NewPlan;
use crate::calendar::SimClock;
use crate::ids::{PegSupply, SupplyKey, WorkRef, job_line};
use crate::shop::Shop;
use crate::stock::add;
use crate::world::{Job, OperationStatus, World};
use crate::{SimError, error};

/// Returns the reference of a planned transfer in the scheduler.
pub(crate) fn transfer_ref(id: PlannedOrderId) -> TransferRef {
    match WorkRef::Planned(id).order_ref() {
        OrderRef::PlannedOrder(key)
        | OrderRef::WorkOrder(key)
        | OrderRef::FirmPlannedOrder(key) => TransferRef::PlannedOrder(key),
    }
}

/// A material row whose times count from the start of the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Assigned {
    pub(crate) row: MaterialRow,
    /// Real order that brings the units, if any.
    supply: Option<SupplyKey>,
}

fn slot(id: u64) -> usize {
    // The plan was read before, so its numbers fit.
    usize::try_from(id).map_or(usize::MAX, |id| id - 1)
}

/// Returns one row for each peg, and one for each need without a peg.
pub(crate) fn plain_rows(
    plan: &CompactPlanningResult<'_>,
    lots: &NewPlan,
    world: &World,
    shop: &Shop<'_>,
    clock: &SimClock,
) -> Result<Vec<Assigned>, SimError> {
    let count = plan.requirements().len();
    let mut parents = vec![false; count];
    for id in plan.requirements().filter_map(|r| r.parent_requirement_id) {
        parents[slot(id.0)] = true;
    }
    // Pegs follow the pools, so collect the pegs of each need first.
    let mut first = vec![0_usize; count + 1];
    for peg in plan.peggings() {
        first[slot(peg.requirement_id.0)] += 1;
    }
    let mut end = 0;
    for place in &mut first {
        end += *place;
        *place = end;
    }
    let mut pegs = vec![0_usize; plan.peggings().len()];
    for (index, peg) in plan.peggings().enumerate() {
        let place = &mut first[slot(peg.requirement_id.0)];
        *place -= 1;
        pegs[*place] = index;
    }

    let mut rows = Vec::with_capacity(pegs.len());
    for (index, need) in plan.requirements().enumerate() {
        let own = &mut pegs[first[index]..first[index + 1]];
        // An expanded phantom has no pegs. Without parts, it has nothing uncovered.
        if parents[index] || (own.is_empty() && need.uncovered_qty.is_zero()) {
            continue;
        }
        let Some(consumer) = consumer(&need, lots, world, shop)? else {
            continue;
        };
        own.sort_unstable();
        let mut assigned = Decimal::ZERO;
        for peg in own.iter() {
            assigned = add(assigned, plan.pegging_at(*peg).pegged_qty)?;
        }
        let row = |supply, uncertain, ready_at| MaterialRow {
            consumer: consumer.clone(),
            line: String::new(),
            part: None,
            growth: None,
            lot: None,
            lot_operation: None,
            has_unassigned: Some(need.required_qty > assigned),
            supply,
            uncertain,
            ready_at,
        };
        if own.is_empty() {
            rows.push(Assigned {
                row: row(Supply::External, false, None),
                supply: None,
            });
        }
        for peg in own {
            let peg = plan.pegging_at(*peg);
            let supply = PegSupply::from_ref(&peg.supply).ok_or_else(|| {
                error::invalid_plan(format!("the factory has no {:?}", peg.supply))
            })?;
            let date = peg.effective_avail_date;
            let ready_at = date
                .map(|date| cutoff(clock, need.node, date))
                .transpose()?;
            let key = match supply {
                PegSupply::Stock => None,
                PegSupply::Order(key) => Some(key),
            };
            rows.push(Assigned {
                row: row(scheduled(key, lots, world), peg.supply_uncertain, ready_at),
                supply: key,
            });
        }
    }
    Ok(rows)
}

// A date after the clock is also after every schedule.
fn cutoff(
    clock: &SimClock,
    node: &PoolNodeKey,
    date: chrono::NaiveDate,
) -> Result<SchedTime, SimError> {
    if date >= clock.start_date() && clock.day_index(date).is_err() {
        return Ok(clock.end_at());
    }
    clock.cutoff(&node.site_location_id, date)
}

// Returns nothing for a need outside the schedule, such as a sale.
fn consumer(
    need: &RequirementView<'_>,
    plan: &NewPlan,
    world: &World,
    shop: &Shop<'_>,
) -> Result<Option<Consumer>, SimError> {
    let unknown = || error::invalid_plan(format!("the factory has no {:?}", need.demand));
    Ok(match &*need.demand {
        DemandRef::PlannedWorkOrder(id) => {
            let lot = plan.lots.get(slot(id.0)).ok_or_else(unknown)?;
            let line = lot.line(need.id).ok_or_else(unknown)?;
            let revision = lot.bom_revision_id.as_ref().ok_or_else(unknown)?;
            let step = shop.step(revision, line.operation)?;
            let order = WorkRef::Planned(*id).order_ref();
            Some(Consumer::Order(order, Some(step.op_id.clone())))
        }
        DemandRef::PlannedTransferOrder(id) => Some(Consumer::Transfer(transfer_ref(*id))),
        demand @ DemandRef::WorkOrderOperationLine(_) => {
            let (id, line) = job_line(demand).ok_or_else(unknown)?;
            let job = world.jobs().get(&id).ok_or_else(unknown)?;
            let line = job.lines.get(line).ok_or_else(unknown)?;
            let step = shop.step(&job.bom_revision_id, line.operation)?;
            let order = WorkRef::Job(id).order_ref();
            Some(Consumer::Order(order, Some(step.op_id.clone())))
        }
        _ => None,
    })
}

// Goods of an order that is not in the schedule count with their date.
fn scheduled(supply: Option<SupplyKey>, plan: &NewPlan, world: &World) -> Supply {
    match supply {
        None => Supply::Inventory,
        Some(SupplyKey::Planned(id)) => match plan.lots.get(slot(id.0)).map(|lot| lot.order_type) {
            Some(OrderType::Work) => Supply::Order(WorkRef::Planned(id).order_ref()),
            Some(OrderType::Transfer) => Supply::Transfer(transfer_ref(id)),
            Some(OrderType::Purchase) | None => Supply::External,
        },
        Some(SupplyKey::Job(id)) if world.jobs().contains_key(&id) => {
            Supply::Order(WorkRef::Job(id).order_ref())
        }
        Some(SupplyKey::Job(_) | SupplyKey::Purchase(_) | SupplyKey::Transfer(_)) => {
            Supply::External
        }
    }
}

/// Returns the end of the last operation of a job, if it runs.
pub(crate) fn known_end(job: &Job) -> Option<SchedTime> {
    match &job.operations.last()?.status {
        OperationStatus::Running(run) => Some(run.end_at),
        _ => None,
    }
}

/// Replaces dates by the times that the factory knows.
///
/// `usable_after` adds the goods processing of a node to an arrival.
/// The times come from promised arrivals, never from the real ones.
pub(crate) fn with_exact_times(
    rows: &mut [Assigned],
    world: &World,
    usable_after: impl Fn(&PoolNodeKey, SchedTime) -> Result<SchedTime, SimError>,
) -> Result<(), SimError> {
    for assigned in rows {
        let Some(key) = assigned.supply else { continue };
        let exact = if let Some(lot) = world.processing().get(&key) {
            Some(lot.usable_at)
        } else {
            match key {
                SupplyKey::Job(id) => {
                    let job = world.jobs().get(&id);
                    let end = job.and_then(|job| Some((job, known_end(job)?)));
                    end.map(|(job, end)| usable_after(&job.node, end))
                        .transpose()?
                }
                SupplyKey::Transfer(id) => world
                    .transfers()
                    .get(&id)
                    .map(|row| usable_after(&row.node, row.promised_arrival_at))
                    .transpose()?,
                SupplyKey::Planned(_) | SupplyKey::Purchase(_) => None,
            }
        };
        if exact.is_some() {
            assigned.row.ready_at = exact;
            assigned.row.uncertain = false;
        }
    }
    Ok(())
}

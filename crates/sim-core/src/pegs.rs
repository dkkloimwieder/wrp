//! Assignments of the factory as the material rows of the scheduler.
//!
//! The rows come only from the [World], so a day without a new plan uses the same code.
//! The scheduler keeps only the latest time of all parts of an operation.

use std::collections::BTreeMap;

use mrp_core::{OrderType, PlannedOrderId, PoolNodeKey};
use rust_decimal::Decimal;
use sched_core::material::{Consumer, MaterialRow, Supply};
use sched_core::{OrderRef, SchedTime, TransferRef};

use crate::calendar::SimClock;
use crate::ids::{NeedKey, PegSupply, SupplyKey, WorkRef};
use crate::shop::Shop;
use crate::stock::{add, subtract};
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

// A date after the clock is also after every schedule.
pub(crate) fn cutoff(
    clock: &SimClock,
    node: &PoolNodeKey,
    date: chrono::NaiveDate,
) -> Result<SchedTime, SimError> {
    if date >= clock.start_date() && clock.day_index(date).is_err() {
        return Ok(clock.end_at());
    }
    clock.cutoff(&node.site_location_id, date)
}

/// Returns the end of the last operation of a job, if it runs.
pub(crate) fn known_end(job: &Job) -> Option<SchedTime> {
    match &job.operations.last()?.status {
        OperationStatus::Running(run) => Some(run.end_at),
        _ => None,
    }
}

/// An open need with all its supplies.
#[derive(Debug)]
struct Shares {
    need: NeedKey,
    supplies: Vec<PegSupply>,
    // Units that no supply brings.
    missing: Decimal,
}

// Every open need of the factory in key order.
fn shares(world: &World) -> Result<Vec<Shares>, SimError> {
    let mut coming = BTreeMap::<NeedKey, (Decimal, Vec<PegSupply>)>::new();
    for (supply, claims) in world.assignments().coming() {
        // A finished job can have fewer good units than planned. The first claims get them.
        let mut rest = world.processing().get(&supply).map(|lot| lot.quantity);
        for claim in claims {
            let units = rest.map_or(claim.quantity, |rest| rest.min(claim.quantity));
            if units.is_zero() {
                break;
            }
            rest = rest.map(|rest| subtract(rest, units)).transpose()?;
            let (sum, supplies) = coming.entry(claim.need).or_default();
            *sum = add(*sum, units)?;
            supplies.push(PegSupply::Order(supply));
        }
    }
    let mut rows = Vec::with_capacity(world.assignments().needs().len());
    for (key, need) in world.assignments().needs() {
        let (units, mut supplies) = coming.remove(&key).unwrap_or_default();
        if !need.reserved().is_zero() {
            supplies.push(PegSupply::Stock);
        }
        rows.push(Shares {
            need: key,
            supplies,
            missing: subtract(need.open(), add(need.reserved(), units)?)?.max(Decimal::ZERO),
        });
    }
    Ok(rows)
}

// Gives the free units of each node to the needs that lack units, in the order of their
// rank. The factory lets a job take free units, so the schedule must have a place for it.
// The units stay free, because this changes only the input of the scheduler.
fn share_free_units(world: &World, rows: &mut [Shares]) -> Result<(), SimError> {
    let mut short = Vec::new();
    for row in rows.iter_mut().filter(|row| !row.missing.is_zero()) {
        // Such a need never takes units.
        if matches!(row.need, NeedKey::Other(_)) {
            continue;
        }
        if let Some(need) = world.assignments().need(row.need) {
            short.push((need.node(), need.rank(), row));
        }
    }
    short.sort_by_key(|(node, rank, row)| (*node, *rank, row.need));
    let mut free = Decimal::ZERO;
    let mut last = None;
    for (node, _, row) in short {
        if last != Some(node) {
            free = world.stock().balance(node).free();
            last = Some(node);
        }
        let units = free.min(row.missing);
        if !units.is_zero() {
            free = subtract(free, units)?;
            row.missing = subtract(row.missing, units)?;
            row.supplies.push(PegSupply::Stock);
        }
    }
    Ok(())
}

/// Returns one row for each supply of an open need, and one for each need without a supply.
///
/// `ready_at` gives the time at which the units of an order are usable. It counts only
/// for an order outside the schedule.
pub(crate) fn material_rows(
    world: &World,
    shop: &Shop<'_>,
    ready_at: impl Fn(SupplyKey) -> Result<Option<SchedTime>, SimError>,
) -> Result<Vec<MaterialRow>, SimError> {
    let mut shares = shares(world)?;
    share_free_units(world, &mut shares)?;
    let mut rows = Vec::new();
    for share in shares {
        let Some(consumer) = consumer_of(share.need, world, shop, None)? else {
            continue;
        };
        let row = |supply, uncertain, ready_at| MaterialRow {
            consumer: consumer.clone(),
            line: String::new(),
            item: None,
            growth: None,
            lot: None,
            lot_operation: None,
            has_unassigned: Some(!share.missing.is_zero()),
            supply,
            uncertain,
            ready_at,
        };
        if share.supplies.is_empty() {
            rows.push(row(Supply::External, false, None));
        }
        for supply in &share.supplies {
            rows.push(match supply {
                PegSupply::Stock => row(Supply::Inventory, false, None),
                PegSupply::Order(key) => {
                    let ready_at = ready_at(*key)?;
                    row(supply_of(*key, world), ready_at.is_none(), ready_at)
                }
            });
        }
    }
    Ok(rows)
}

// Returns nothing for a need outside the schedule, such as a sale.
pub(crate) fn consumer_of(
    need: NeedKey,
    world: &World,
    shop: &Shop<'_>,
    shared: Option<&crate::assign::Routes>,
) -> Result<Option<Consumer>, SimError> {
    let unknown = || error::invalid_plan(format!("the factory has no {need:?}"));
    let (work, revision, operation) = match need {
        NeedKey::PlannedLine(id, requirement) => {
            let lot = world.lots().get(&id).ok_or_else(unknown)?;
            let line = lot.line(requirement).ok_or_else(unknown)?;
            let revision = lot.bom_revision_id.as_ref().ok_or_else(unknown)?;
            // A shared kit uses the parent step. Fixed links keep the conversion step.
            let operation = if let Some(routes) = shared
                && line.path.len() > 1
            {
                let kit = shop.line_id(&line.path[0]).ok_or_else(unknown)?;
                routes.lines.get(kit).ok_or_else(unknown)?.operation
            } else {
                line.operation
            };
            (WorkRef::Planned(id), revision, operation)
        }
        NeedKey::JobLine(id, line) => {
            let job = world.jobs().get(&id).ok_or_else(unknown)?;
            let line = job.lines.get(line).ok_or_else(unknown)?;
            (WorkRef::Job(id), &job.bom_revision_id, line.operation)
        }
        NeedKey::PlannedTransfer(id, _) => {
            return Ok(Some(Consumer::Transfer(transfer_ref(id))));
        }
        NeedKey::Transfer(id, _) => {
            return Ok(Some(Consumer::Transfer(id.transfer_ref())));
        }
        NeedKey::Sale(..) | NeedKey::Other(_) => return Ok(None),
    };
    let step = shop.step(revision, operation)?;
    Ok(Some(Consumer::Order(
        work.order_ref(),
        Some(step.op_id.clone()),
    )))
}

// Goods of an order that is not in the schedule count with their time.
pub(crate) fn supply_of(supply: SupplyKey, world: &World) -> Supply {
    match supply {
        SupplyKey::Planned(id) => match world.lots().get(&id).map(|lot| lot.order_type) {
            Some(OrderType::Work) => Supply::Order(WorkRef::Planned(id).order_ref()),
            Some(OrderType::Transfer) => Supply::Transfer(transfer_ref(id)),
            Some(OrderType::Purchase) | None => Supply::External,
        },
        SupplyKey::Job(id) if world.jobs().contains_key(&id) => {
            Supply::Order(WorkRef::Job(id).order_ref())
        }
        SupplyKey::Transfer(id) if world.ordered().contains_key(&id) => {
            Supply::Transfer(id.transfer_ref())
        }
        SupplyKey::Job(_) | SupplyKey::Purchase(_) | SupplyKey::Transfer(_) => Supply::External,
    }
}

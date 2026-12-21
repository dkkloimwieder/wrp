//! Project availability along actual assignments after netting (section 4.4).

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use rust_decimal::Decimal;

use crate::{
    ActionMessage, ActionTarget, ActionType, EnabledSupply, ItemSource, OrderType, Pegging,
    PlanError, PlannedOrder, PlanningResult, PlanningSnapshot, PoolNodeKey, ReqId, Requirement,
    SourceType, SupplyOccurrence, SupplyRef, SupplyType, error, net, qty,
    schedule::{CalendarIndex, add_gr_days, add_run_days},
};

mod recommend;
mod reconcile;
mod safety;
#[cfg(test)]
mod tests;

/// In this order, max ignores usable stock and propagates any unknown input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Projected {
    Immediate,
    On(NaiveDate),
    Unknown,
}

impl Projected {
    fn date(self) -> Option<NaiveDate> {
        match self {
            Self::On(date) => Some(date),
            Self::Immediate | Self::Unknown => None,
        }
    }
}

type Dates = BTreeMap<SupplyRef, Projected>;

fn peg_date(peg: &Pegging, dates: &Dates) -> Projected {
    if peg.supply_uncertain {
        return Projected::Unknown;
    }
    match peg.supply {
        SupplyRef::AggregatedInventory(_)
        | SupplyRef::LotInventory { .. }
        | SupplyRef::HardInventory { .. } => Projected::Immediate,
        SupplyRef::External { .. } | SupplyRef::Planned(_) => dates[&peg.supply],
    }
}

struct Assignments {
    unassigned: Decimal,
    pegs: Vec<usize>,
}

impl Assignments {
    fn coverage(&self, pegs: &[Pegging], dates: &Dates) -> Projected {
        if self.unassigned > Decimal::ZERO {
            return Projected::Unknown;
        }
        self.pegs.iter().fold(Projected::Immediate, |latest, &i| {
            latest.max(peg_date(&pegs[i], dates))
        })
    }
}

enum Timing<'a> {
    Existing(&'a SupplyOccurrence),
    Planned {
        order: &'a PlannedOrder,
        source: &'a ItemSource,
        gr_days: u32,
    },
}

struct Supply<'a> {
    timing: Timing<'a>,
    inputs: Vec<&'a Requirement>,
}

fn enabled_key(enabled: &EnabledSupply) -> SupplyRef {
    let (supply_type, id) = match enabled {
        EnabledSupply::WorkOrder(id) => (SupplyType::WorkOrder, id),
        EnabledSupply::TransferAwaitingDispatch(id) => (SupplyType::TransferAwaitingDispatch, id),
        EnabledSupply::FirmPlannedOrder(id) => (SupplyType::FirmPlannedOrder, id),
        EnabledSupply::PlannedOrder(id) => return SupplyRef::Planned(*id),
    };
    SupplyRef::External {
        supply_type,
        id: id.clone(),
    }
}

struct Dependencies<'a> {
    supplies: BTreeMap<SupplyRef, Supply<'a>>,
    assignments: BTreeMap<ReqId, Assignments>,
}

/// Index actual inputs independently of today's sourcing routes.
fn index<'a>(
    snapshot: &'a PlanningSnapshot,
    result: &'a PlanningResult,
    requirement_keys: &BTreeMap<ReqId, String>,
) -> Result<Dependencies<'a>, PlanError> {
    let sites: BTreeSet<_> = snapshot
        .sites
        .iter()
        .filter(|s| {
            snapshot
                .scope_subsidiary_id
                .as_ref()
                .is_none_or(|scope| scope == &s.subsidiary_id)
        })
        .map(|s| &s.site_location_id)
        .collect();
    let policies: BTreeMap<_, _> = snapshot
        .policies
        .iter()
        .map(|p| ((&p.item_id, &p.site_location_id), p))
        .collect();
    let sources: BTreeMap<_, _> = snapshot.sources.iter().map(|s| (&s.id, s)).collect();
    let mut supplies = BTreeMap::new();
    for receipt in &snapshot.supplies {
        if sites.contains(&receipt.node.site_location_id) {
            let key = SupplyRef::External {
                supply_type: receipt.supply_type,
                id: receipt.id.clone(),
            };
            supplies.insert(
                key,
                Supply {
                    timing: Timing::Existing(receipt),
                    inputs: vec![],
                },
            );
        }
    }
    for order in &result.planned_orders {
        let policy = policies[&(&order.node.item_id, &order.node.site_location_id)];
        let timing = Timing::Planned {
            order,
            source: sources[&order.item_source_id],
            gr_days: policy.gr_processing_days,
        };
        supplies.insert(
            SupplyRef::Planned(order.id),
            Supply {
                timing,
                inputs: vec![],
            },
        );
    }

    let mut assignments = BTreeMap::new();
    // Netting emits requirements in ReqId order and pegs in stable assignment order.
    for row in &result.requirements {
        let policy = policies[&(&row.node.item_id, &row.node.site_location_id)];
        if policy.phantom && !policy.requires_engineering_def {
            // Only the expanded leaves consume supply. They retain enables_supply.
            continue;
        }
        assignments.insert(
            row.id,
            Assignments {
                unassigned: row.required_qty,
                pegs: vec![],
            },
        );
        if let Some(enabled) = &row.enables_supply
            && let Some(supply) = supplies.get_mut(&enabled_key(enabled))
        {
            // An in-scope dispatch can enable an out-of-scope transfer.
            supply.inputs.push(row);
        }
    }
    // A job's inputs can belong to different graph nodes. Visit them by
    // their business lineage so node visitation cannot choose a cycle target.
    for supply in supplies.values_mut() {
        supply.inputs.sort_by_key(|row| &requirement_keys[&row.id]);
    }
    for (i, peg) in result.peggings.iter().enumerate() {
        let Some(row) = assignments.get_mut(&peg.requirement_id) else {
            return Err(error::internal_invariant(format!(
                "peg must belong to a stock requirement: {peg:?}"
            )));
        };
        row.unassigned = qty::checked_sub(row.unassigned, peg.pegged_qty)?;
        row.pegs.push(i);
    }
    Ok(Dependencies {
        supplies,
        assignments,
    })
}

/// Project each supply once, then settle the dates on its pegs and consumer requirements.
///
/// Append cycle messages first, then input delays, each in supply key order after netting.
pub(crate) fn run(
    snapshot: &PlanningSnapshot,
    calendars: &CalendarIndex<'_>,
    inputs: &net::ProjectionInputs<'_>,
    result: &mut PlanningResult,
) -> Result<(), PlanError> {
    let dependencies = index(snapshot, result, &inputs.requirement_keys)?;
    let (dates, actions) = walk(
        &dependencies,
        &result.peggings,
        snapshot.snapshot_date,
        calendars,
    )?;
    let assignments = dependencies.assignments;
    result.actions.extend(actions);

    // Use settled dates for the floor while the pegs still identify receipts
    // that were outside the ordinary queue at netting time.
    let mut margins = BTreeMap::new();
    for floor in &inputs.safety_floors {
        let margin = safety::report(floor, snapshot, &dates, &assignments, result)?;
        margins.insert(&floor.node, margin);
    }
    for order in &mut result.planned_orders {
        order.projected_available_date = dates[&SupplyRef::Planned(order.id)].date();
    }
    for row in &result.requirements {
        let Some(input) = assignments.get(&row.id) else {
            continue;
        };
        for &i in &input.pegs {
            let peg = &mut result.peggings[i];
            let projected = peg_date(peg, &dates);
            peg.effective_avail_date = projected.date();
            peg.supply_uncertain = projected == Projected::Unknown;
            peg.late = projected.date().is_some_and(|d| d > row.need_date);
        }
    }
    reconcile::run(snapshot, result, &assignments)?;
    recommend::run(
        snapshot,
        calendars,
        &assignments,
        &dates,
        &inputs.receipts,
        margins,
        result,
    )?;
    Ok(())
}

fn walk(
    dependencies: &Dependencies<'_>,
    pegs: &[Pegging],
    snapshot_date: NaiveDate,
    calendars: &CalendarIndex<'_>,
) -> Result<(Dates, Vec<ActionMessage>), PlanError> {
    enum Step<'a> {
        Visit(&'a SupplyRef),
        Finish(&'a SupplyRef),
    }
    let Dependencies {
        supplies,
        assignments,
    } = dependencies;
    let mut dates = Dates::new();
    let mut cycles = BTreeSet::new();
    let mut delayed = BTreeSet::new();
    let mut visiting = BTreeSet::new();
    let mut stack = Vec::new();
    // Every cycle includes an existing receipt because planned routes form
    // a DAG. Visit those roots first, in business order, before any remaining lots.
    let mut roots: Vec<_> = supplies.keys().collect();
    roots.sort_unstable_by_key(|key| match supplies[*key].timing {
        Timing::Existing(receipt) => (false, receipt.durable_key.as_str(), *key),
        Timing::Planned { .. } => (true, "", *key),
    });
    for root in roots {
        stack.push(Step::Visit(root));
        while let Some(step) = stack.pop() {
            match step {
                Step::Visit(key) => {
                    if dates.contains_key(key) {
                        continue;
                    }
                    visiting.insert(key);
                    stack.push(Step::Finish(key));
                    // Reverse both lists so the stack visits the first assignment first.
                    let inputs = supplies[key]
                        .inputs
                        .iter()
                        .flat_map(|row| &assignments[&row.id].pegs);
                    for &i in inputs.rev() {
                        let child = &pegs[i].supply;
                        if visiting.contains(child) {
                            // Parallel pegs on the same back edge close only one cycle.
                            // The pending finishes carry Unknown back along the path.
                            cycles.insert((child, key));
                            dates.insert(child.clone(), Projected::Unknown);
                        } else if matches!(
                            child,
                            SupplyRef::External { .. } | SupplyRef::Planned(_)
                        ) {
                            stack.push(Step::Visit(child));
                        }
                    }
                }
                Step::Finish(key) => {
                    visiting.remove(key);
                    if dates.contains_key(key) {
                        // A back edge already settled this supply and owns its message.
                        continue;
                    }
                    let supply = &supplies[key];
                    let inputs = supply
                        .inputs
                        .iter()
                        .map(|row| (row.need_date, assignments[&row.id].coverage(pegs, &dates)));
                    let projected = supply.timing.project(inputs, snapshot_date, calendars)?;
                    // Only dependent supplies can have a late component.
                    if !supply.inputs.is_empty() && supply.timing.late_or_unknown(projected) {
                        delayed.insert(key);
                    }
                    dates.insert(key.clone(), projected);
                }
            }
        }
    }
    let mut actions = Vec::with_capacity(cycles.len() + delayed.len());
    for (key, from) in cycles {
        let via = &supplies[from].timing.node().item_id.0;
        let timing = &supplies[key].timing;
        let item = &timing.node().item_id.0;
        actions.push(timing.message(
            ActionType::DependencyCycle,
            None,
            format!("A dependency cycle through item {via} blocks item {item}."),
        )?);
    }
    for key in delayed {
        let timing = &supplies[key].timing;
        let item = &timing.node().item_id.0;
        let date = dates[key].date();
        let reason = match (date, timing) {
            (Some(day), _) => format!("Item {item} is projected to be available late on {day}."),
            (None, Timing::Existing(receipt))
                if net::receipt_timing(receipt, snapshot_date, calendars)?.1 =>
            {
                let key = if receipt.durable_key.is_empty() {
                    &receipt.id.0
                } else {
                    &receipt.durable_key
                };
                format!("Receipt {key} for item {item} is uncertain.")
            }
            (None, _) => format!("An input prevents a reliable availability date for item {item}."),
        };
        actions.push(timing.message(ActionType::LateComponent, date, reason)?);
    }
    Ok((dates, actions))
}

impl Timing<'_> {
    fn node(&self) -> &PoolNodeKey {
        match self {
            Self::Existing(receipt) => &receipt.node,
            Self::Planned { order, .. } => &order.node,
        }
    }

    fn nominal_date(&self) -> Option<NaiveDate> {
        match self {
            Self::Existing(receipt) => receipt.available_date,
            Self::Planned { order, .. } => Some(order.available_date),
        }
    }

    fn late_or_unknown(&self, projected: Projected) -> bool {
        match projected {
            Projected::Unknown => true,
            Projected::On(date) => self.nominal_date().is_some_and(|nominal| date > nominal),
            Projected::Immediate => false,
        }
    }

    fn message(
        &self,
        action_type: ActionType,
        suggested_date: Option<NaiveDate>,
        reason: String,
    ) -> Result<ActionMessage, PlanError> {
        let (target, quantity) = match self {
            Self::Existing(receipt) => (net::receipt_target(receipt)?, receipt.remaining_qty),
            Self::Planned { order, .. } => (ActionTarget::PlannedOrder(order.id), order.quantity),
        };
        Ok(ActionMessage {
            node: self.node().clone(),
            target,
            action_type,
            scheduled_date: self.nominal_date(),
            suggested_date,
            scheduled_qty: Some(quantity),
            suggested_qty: None,
            reason,
        })
    }

    fn project(
        &self,
        inputs: impl ExactSizeIterator<Item = (NaiveDate, Projected)>,
        snapshot_date: NaiveDate,
        calendars: &CalendarIndex<'_>,
    ) -> Result<Projected, PlanError> {
        match self {
            Self::Planned {
                order,
                source,
                gr_days,
            } => {
                let latest = inputs.map(|(_, date)| date).max();
                if latest == Some(Projected::Unknown) {
                    return Ok(Projected::Unknown);
                }
                let input_date = latest.and_then(Projected::date);
                let Some(start) = input_date.filter(|&date| date > order.release_date) else {
                    return Ok(Projected::On(order.available_date));
                };
                let schedule = calendars
                    .for_quantity(source, order.quantity)?
                    .forward(start, *gr_days)?;
                Ok(Projected::On(
                    order.available_date.max(schedule.available_date),
                ))
            }
            Self::Existing(receipt) => {
                let (date, uncertain) = net::receipt_timing(receipt, snapshot_date, calendars)?;
                if uncertain {
                    return Ok(Projected::Unknown);
                }
                // Work needs production time even without materials, before and after conversion.
                let work = receipt.supply_type == SupplyType::WorkOrder
                    || (receipt.supply_type == SupplyType::FirmPlannedOrder
                        && receipt.firm_planned_order_type == Some(OrderType::Work));
                if inputs.len() == 0 && (!work || receipt.remaining_run_days.is_none()) {
                    return Ok(date.map_or(Projected::Unknown, Projected::On));
                }
                // Keep the original floor and honor a later revised ETA so propagation
                // never promises availability earlier than netting did.
                let floor = receipt.available_date.max(date);
                existing(receipt, floor, inputs, snapshot_date, calendars)
            }
        }
    }
}

fn existing(
    receipt: &SupplyOccurrence,
    floor: Option<NaiveDate>,
    inputs: impl Iterator<Item = (NaiveDate, Projected)>,
    snapshot_date: NaiveDate,
    calendars: &CalendarIndex<'_>,
) -> Result<Projected, PlanError> {
    let order_type = match receipt.supply_type {
        SupplyType::WorkOrder => OrderType::Work,
        SupplyType::TransferAwaitingDispatch => OrderType::Transfer,
        SupplyType::FirmPlannedOrder => {
            let Some(order_type) = receipt.firm_planned_order_type else {
                return Ok(Projected::Unknown);
            };
            order_type
        }
        _ => {
            return Err(error::internal_invariant(format!(
                "only jobs, dispatches and firm planned orders can have inputs: {receipt:?}"
            )));
        }
    };
    let dest = &receipt.node.site_location_id;
    let (source_type, origin) = match order_type {
        OrderType::Work => (SourceType::Make, dest),
        OrderType::Purchase => (SourceType::Buy, dest),
        OrderType::Transfer => {
            let Some(origin) = &receipt.src_site_location_id else {
                return Err(error::internal_invariant(format!(
                    "validated transfer must have a dispatch site: {receipt:?}"
                )));
            };
            (SourceType::Transfer, origin)
        }
    };
    let release = calendars.site(origin)?;
    let start = release.next_working_day(
        receipt
            .start_date
            .unwrap_or(snapshot_date)
            .max(snapshot_date),
    )?;
    let mut ready = start;
    let mut delay = 0;
    for (need, coverage) in inputs {
        let available = match coverage {
            Projected::Unknown => return Ok(Projected::Unknown),
            // Stock pegs stay undated, but their projected coverage starts on Day 0.
            Projected::Immediate => snapshot_date,
            Projected::On(date) => date,
        };
        if receipt.supply_type != SupplyType::WorkOrder {
            ready = ready.max(available);
        } else if available > need {
            // An operation can start partway through the job. Count only
            // working days lost at that operation, keeping the largest slip.
            let mut operation = release.next_working_day(need)?;
            let mut late = 0;
            while operation < available {
                operation = release.add_working_days(operation, 1)?;
                late += 1;
            }
            delay = delay.max(late);
        }
    }
    let Some(days) = receipt.remaining_run_days else {
        // Without a duration only an undelayed floor is defensible.
        return Ok(floor
            .filter(|_| ready == start && delay == 0)
            .map_or(Projected::Unknown, Projected::On));
    };
    let destination = calendars.site(dest)?;
    let mut arrival = add_run_days(source_type, &release, &destination, ready, days)?;
    if delay > 0 {
        // The attainable start may already account for some of the delay.
        let scheduled = receipt.fixed_receipt_date.unwrap_or(arrival);
        arrival = arrival.max(destination.add_working_days(scheduled, delay)?);
    }
    let available = add_gr_days(&destination, arrival, receipt.gr_processing_days)?;
    Ok(Projected::On(
        floor.map_or(available, |date| date.max(available)),
    ))
}

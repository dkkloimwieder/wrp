//! Project availability along actual assignments after netting (section 4.4).

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use rust_decimal::Decimal;

use crate::{
    ActionMessage, ActionTarget, ActionType, CompactPlanningResult, EnabledSupply, OrderType,
    PlanError, PlannedOrderId, PlanningSnapshot, PoolNodeKey, SourceType, SupplyOccurrence,
    SupplyRef, SupplyType,
    compact::{Order, Peg},
    error, net,
    pages::Pages,
    qty,
    schedule::{CalendarIndex, add_gr_days, add_run_days},
};

mod recommend;
mod reconcile;
mod safety;
#[cfg(test)]
mod tests;

/// In this order, max ignores usable stock and propagates any unknown input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Projected {
    Immediate,
    On(NaiveDate),
    Unknown,
}

impl Projected {
    pub(crate) fn date(self) -> Option<NaiveDate> {
        match self {
            Self::On(date) => Some(date),
            Self::Immediate | Self::Unknown => None,
        }
    }
}

// External keys precede planned orders in SupplyRef order. Preserve that order
// so sorting message targets by position has exactly the original tie breaks.
struct SupplyIndex(BTreeMap<SupplyRef, usize>);

impl SupplyIndex {
    fn slot(&self, key: &SupplyRef) -> Option<usize> {
        match key {
            SupplyRef::Planned(id) => Some(self.0.len() + id.slot()),
            SupplyRef::External { .. } => self.0.get(key).copied(),
            _ => None,
        }
    }
}

struct Dates<'a> {
    index: &'a SupplyIndex,
    values: Vec<Option<Projected>>,
}

impl std::ops::Index<&SupplyRef> for Dates<'_> {
    type Output = Projected;
    #[expect(
        clippy::expect_used,
        reason = "access before projection is an internal bug"
    )]
    fn index(&self, key: &SupplyRef) -> &Projected {
        let date = self.index.slot(key).and_then(|i| self.values[i].as_ref());
        date.expect("every in-scope receipt and order must have a settled projection")
    }
}

fn peg_date(peg: &Peg, dates: &Dates) -> Projected {
    if peg.supply_uncertain {
        return Projected::Unknown;
    }
    let supply = peg.supply();
    match *supply {
        SupplyRef::AggregatedInventory(_)
        | SupplyRef::LotInventory { .. }
        | SupplyRef::HardInventory { .. } => Projected::Immediate,
        SupplyRef::External { .. } | SupplyRef::Planned(_) => dates[&supply],
    }
}

struct AssignmentIndex {
    // None marks an expanded phantom, which has no assignments.
    unassigned: Vec<Option<Decimal>>,
    offsets: Vec<usize>,
    indices: Vec<usize>,
}

impl AssignmentIndex {
    fn build(mut unassigned: Vec<Option<Decimal>>, pegs: &Pages<Peg>) -> Result<Self, PlanError> {
        // Count, prefix sum, then fill backwards. This preserves even interleaved
        // hard and soft assignments without reordering the public ledger.
        let mut offsets = vec![0; unassigned.len() + 1];
        for peg in pegs.iter() {
            let i = peg.requirement_id.slot();
            let Some(Some(open)) = unassigned.get_mut(i) else {
                return Err(error::internal_invariant(format!(
                    "peg must belong to a stock requirement: {peg:?}"
                )));
            };
            *open = qty::checked_sub(*open, peg.pegged_qty)?;
            offsets[i] += 1;
        }
        let mut end = 0;
        for offset in &mut offsets {
            end += *offset;
            *offset = end;
        }
        let mut indices = vec![0; pegs.len()];
        for (i, peg) in pegs.iter().enumerate().rev() {
            let offset = &mut offsets[peg.requirement_id.slot()];
            *offset -= 1;
            indices[*offset] = i;
        }
        Ok(Self {
            unassigned,
            offsets,
            indices,
        })
    }

    fn get(&self, i: usize) -> Option<Assignments<'_>> {
        Some(Assignments {
            unassigned: self.unassigned[i]?,
            pegs: &self.indices[self.offsets[i]..self.offsets[i + 1]],
        })
    }

    #[expect(
        clippy::expect_used,
        reason = "only stock requirements enter the graph"
    )]
    fn stock(&self, i: usize) -> Assignments<'_> {
        self.get(i)
            .expect("only stock requirements can consume supply")
    }
}

struct Assignments<'a> {
    unassigned: Decimal,
    pegs: &'a [usize],
}

impl Assignments<'_> {
    fn coverage(&self, pegs: &Pages<Peg>, dates: &Dates) -> Projected {
        if self.unassigned > Decimal::ZERO {
            return Projected::Unknown;
        }
        self.pegs.iter().fold(Projected::Immediate, |latest, &i| {
            latest.max(peg_date(&pegs[i], dates))
        })
    }
}

pub(crate) enum Timing<'a> {
    Existing(&'a SupplyOccurrence),
    Planned {
        order: &'a Order<'a>,
        id: PlannedOrderId,
        gr_days: u32,
    },
}

struct Supply<'a> {
    timing: Timing<'a>,
    inputs: Vec<usize>,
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
    index: SupplyIndex,
    supplies: Vec<Supply<'a>>,
    assignments: AssignmentIndex,
}

/// Index actual inputs independently of today's sourcing routes.
fn index<'a>(
    snapshot: &'a PlanningSnapshot,
    result: &'a CompactPlanningResult,
    requirement_keys: crate::pages::Pages<net::Lineage<'_>>,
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
    let mut external: Vec<_> = snapshot
        .supplies
        .iter()
        .filter(|receipt| sites.contains(&receipt.node.site_location_id))
        .collect();
    external.sort_unstable_by_key(|receipt| (receipt.supply_type, &receipt.id));
    let mut supplies = Vec::with_capacity(external.len() + result.planned_orders.len());
    let mut positions = BTreeMap::new();
    for receipt in external {
        let key = SupplyRef::External {
            supply_type: receipt.supply_type,
            id: receipt.id.clone(),
        };
        positions.insert(key, supplies.len());
        supplies.push(Supply {
            timing: Timing::Existing(receipt),
            inputs: vec![],
        });
    }
    let index = SupplyIndex(positions);
    for (i, order) in result.planned_orders.iter().enumerate() {
        let policy = policies[&(&order.node.item_id, &order.node.site_location_id)];
        let timing = Timing::Planned {
            order,
            id: PlannedOrderId::from_slot(i),
            gr_days: policy.gr_processing_days,
        };
        supplies.push(Supply {
            timing,
            inputs: vec![],
        });
    }

    let mut expanded_phantoms = Vec::with_capacity(result.requirements.len());
    for (position, row) in result.requirements.iter().enumerate() {
        let policy = policies[&(&row.node.item_id, &row.node.site_location_id)];
        let expanded = policy.phantom && !policy.requires_engineering_def;
        expanded_phantoms.push(expanded);
        if expanded {
            // Only the expanded leaves consume supply. They retain enables_supply.
            continue;
        }
        if let Some(enabled) = row.enabled()
            && let Some(i) = index.slot(&enabled_key(&enabled))
        {
            // An in-scope dispatch can enable an out-of-scope transfer.
            supplies[i].inputs.push(position);
        }
    }

    // A job's inputs can belong to different graph nodes. Visit them by
    // their business lineage so node visitation cannot choose a cycle target.
    for supply in &mut supplies {
        supply
            .inputs
            .sort_by(|&a, &b| requirement_keys[a].compare(&requirement_keys[b]));
    }

    drop(requirement_keys);
    let unassigned = result
        .requirements
        .iter()
        .zip(expanded_phantoms)
        .map(|(row, expanded)| (!expanded).then_some(row.required_qty))
        .collect();
    let assignments = AssignmentIndex::build(unassigned, &result.peggings)?;
    Ok(Dependencies {
        index,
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
    inputs: net::ProjectionInputs<'_>,
    result: &mut CompactPlanningResult,
) -> Result<(), PlanError> {
    let dependencies = index(snapshot, result, inputs.requirement_keys)?;

    let (dates, actions) = walk(
        &dependencies.index,
        &dependencies.supplies,
        &dependencies.assignments,
        result,
        snapshot.snapshot_date,
        calendars,
    )?;

    drop(dependencies.supplies);
    let assignments = dependencies.assignments;
    result.actions.extend(actions);

    // Use settled dates for the floor while the pegs still identify receipts
    // that were outside the ordinary queue at netting time.
    let mut margins = BTreeMap::new();
    for floor in &inputs.safety_floors {
        let margin = safety::report(floor, snapshot, &dates, &assignments, result)?;
        margins.insert(&floor.node, margin);
    }
    for i in 0..result.planned_orders.len() {
        let key = SupplyRef::Planned(PlannedOrderId::from_slot(i));
        result.planned_orders[i].projected_available_date = dates[&key].date();
    }
    for (position, row) in result.requirements.iter().enumerate() {
        let Some(input) = assignments.get(position) else {
            continue;
        };
        for &i in input.pegs {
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
        assignments,
        &dates,
        &recommend::Receipts {
            unassigned: &inputs.receipts,
            firm_needs: &inputs.firm_needs,
        },
        margins,
        result,
    )
}

fn walk<'a>(
    index: &'a SupplyIndex,
    supplies: &[Supply<'_>],
    assignments: &AssignmentIndex,
    result: &CompactPlanningResult,
    snapshot_date: NaiveDate,
    calendars: &CalendarIndex<'_>,
) -> Result<(Dates<'a>, Vec<ActionMessage>), PlanError> {
    let pegs = &result.peggings;
    enum Step {
        Visit(usize),
        Finish(usize),
    }
    let mut dates = Dates {
        index,
        values: vec![None; supplies.len()],
    };
    let mut cycles = BTreeSet::new();
    let mut delayed = BTreeSet::new();
    let mut visiting = vec![false; supplies.len()];
    let mut stack = Vec::new();
    // Every cycle includes an existing receipt because planned routes form
    // a DAG. Visit those roots first, in business order, before any remaining lots.
    let first_planned = index.0.len();
    let mut roots: Vec<_> = (0..first_planned).collect();
    roots.sort_unstable_by_key(|&key| match supplies[key].timing {
        Timing::Existing(receipt) => (receipt.durable_key.as_str(), key),
        Timing::Planned { .. } => ("", key),
    });
    for root in roots.into_iter().chain(first_planned..supplies.len()) {
        stack.push(Step::Visit(root));
        while let Some(step) = stack.pop() {
            match step {
                Step::Visit(key) => {
                    if dates.values[key].is_some() {
                        continue;
                    }
                    visiting[key] = true;
                    stack.push(Step::Finish(key));
                    // Reverse both lists so the stack visits the first assignment first.
                    let inputs = supplies[key]
                        .inputs
                        .iter()
                        .flat_map(|&i| assignments.stock(i).pegs);
                    for &i in inputs.rev() {
                        let Some(child) = index.slot(&pegs[i].supply()) else {
                            continue;
                        };
                        if visiting[child] {
                            // Parallel pegs on the same back edge close only one cycle.
                            // The pending finishes carry Unknown back along the path.
                            cycles.insert((child, key));
                            dates.values[child] = Some(Projected::Unknown);
                        } else {
                            stack.push(Step::Visit(child));
                        }
                    }
                }
                Step::Finish(key) => {
                    visiting[key] = false;
                    if dates.values[key].is_some() {
                        // A back edge already settled this supply and owns its message.
                        continue;
                    }
                    let supply = &supplies[key];
                    let inputs = supply.inputs.iter().map(|&i| {
                        (
                            result.requirements[i].need_date,
                            assignments.stock(i).coverage(pegs, &dates),
                        )
                    });
                    let projected = supply.timing.project(inputs, snapshot_date, calendars)?;
                    // Only dependent supplies can have a late component. An overdue
                    // order covers its needs, so this message must report it in any case.
                    if supply.timing.is_overdue(snapshot_date)
                        || !supply.inputs.is_empty() && supply.timing.late_or_unknown(projected)
                    {
                        delayed.insert(key);
                    }
                    dates.values[key] = Some(projected);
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
        let date = dates.values[key].and_then(Projected::date);
        let reason = match (date, timing) {
            (Some(day), Timing::Existing(receipt)) if timing.is_overdue(snapshot_date) => {
                let key = receipt_name(receipt);
                format!("Receipt {key} for item {item} is overdue. It is expected on {day}.")
            }
            (None, Timing::Existing(receipt)) if timing.is_overdue(snapshot_date) => {
                let key = receipt_name(receipt);
                format!(
                    "Receipt {key} for item {item} is overdue. An input prevents a reliable availability date."
                )
            }
            (Some(day), _) => {
                let days = timing
                    .nominal_date()
                    .map_or(0, |due| (day - due).num_days());
                format!("Item {item} is projected to arrive {days} days late on {day}.")
            }
            (None, Timing::Existing(receipt))
                if net::receipt_timing(receipt, snapshot_date, calendars)?.is_none() =>
            {
                let key = receipt_name(receipt);
                format!("Receipt {key} for item {item} is uncertain.")
            }
            (None, _) => format!("An input prevents a reliable availability date for item {item}."),
        };
        actions.push(timing.message(ActionType::LateComponent, date, reason)?);
    }
    Ok((dates, actions))
}

fn receipt_name(receipt: &SupplyOccurrence) -> &str {
    if receipt.durable_key.is_empty() {
        &receipt.id.0
    } else {
        &receipt.durable_key
    }
}

impl Timing<'_> {
    fn is_overdue(&self, snapshot_date: NaiveDate) -> bool {
        matches!(self, Self::Existing(receipt) if net::is_overdue(receipt, snapshot_date))
    }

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
            Self::Planned { order, id, .. } => (ActionTarget::PlannedOrder(*id), order.quantity()),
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

    pub(crate) fn project(
        &self,
        inputs: impl ExactSizeIterator<Item = (NaiveDate, Projected)>,
        snapshot_date: NaiveDate,
        calendars: &CalendarIndex<'_>,
    ) -> Result<Projected, PlanError> {
        match self {
            Self::Planned { order, gr_days, .. } => {
                let latest = inputs.map(|(_, date)| date).max();
                if latest == Some(Projected::Unknown) {
                    return Ok(Projected::Unknown);
                }
                let input_date = latest.and_then(Projected::date);
                let Some(start) = input_date.filter(|&date| date > order.release_date) else {
                    return Ok(Projected::On(order.available_date));
                };
                let schedule = calendars
                    .for_quantity(order.source, order.start_qty)?
                    .forward(start, *gr_days)?;
                Ok(Projected::On(
                    order.available_date.max(schedule.available_date),
                ))
            }
            Self::Existing(receipt) => {
                let Some(date) = net::receipt_timing(receipt, snapshot_date, calendars)? else {
                    return Ok(Projected::Unknown);
                };
                // Work needs production time even without materials, before and after conversion.
                let work = receipt.supply_type == SupplyType::WorkOrder
                    || (receipt.supply_type == SupplyType::FirmPlannedOrder
                        && receipt.firm_planned_order_type == Some(OrderType::Work));
                if inputs.len() == 0 && (!work || receipt.remaining_run_days.is_none()) {
                    return Ok(Projected::On(date));
                }
                if receipt.revised_eta_date.is_some() && work {
                    return Ok(Projected::On(date));
                }
                let floor = Some(date);
                existing(receipt, floor, inputs, snapshot_date, calendars)
            }
        }
    }
}

/// Earliest receipt before any delay from other inputs.
pub(crate) fn earliest_receipt(
    receipt: &SupplyOccurrence,
    today: NaiveDate,
    calendars: &CalendarIndex<'_>,
) -> Result<Option<NaiveDate>, PlanError> {
    Ok(Timing::Existing(receipt)
        .project(std::iter::empty(), today, calendars)?
        .date())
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

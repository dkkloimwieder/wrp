//! Receipt advice from final assignments and projected dates. No supply or peg is moved.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use rust_decimal::Decimal;

use super::{AssignmentIndex, Dates, Projected, Timing, peg_date, safety::Margin};
use crate::{
    ActionMessage, ActionTarget, ActionType, CompactPlanningResult, ExtKey, ItemSource, PlanError,
    PlannedOrderId, PlanningSnapshot, PoolNodeKey, SafetyStockPolicy, SourceType, SupplyOccurrence,
    SupplyRef, SupplyType, net, qty,
    schedule::{CalendarIndex, add_gr_days, receipt_by},
};

#[derive(Default)]
struct PoolDemand {
    review_uncertain: bool,
    late_pegs: Vec<(Projected, Decimal)>,
    alternatives: BTreeMap<SupplyRef, Decimal>,
    rescheduled_out: BTreeMap<SupplyRef, NaiveDate>,
}

/// Open orders that netting leaves for the advice.
pub(super) struct Receipts<'a> {
    pub(super) unassigned: &'a [net::UnassignedReceipt<'a>],
    /// Firm orders that are late only because hours moved their need.
    pub(super) kept_firm_orders: &'a BTreeSet<ExtKey>,
}

/// Assess unused balances and the earliest assigned need from the same final pegs.
///
/// A pure reserve refill has no customer peg. Its alternatives still protect the safety floor.
pub(super) fn run(
    snapshot: &PlanningSnapshot,
    calendars: &CalendarIndex<'_>,
    assignments: AssignmentIndex,
    dates: &Dates,
    receipts: &Receipts<'_>,
    mut margins: BTreeMap<&PoolNodeKey, Margin>,
    result: &mut CompactPlanningResult,
) -> Result<(), PlanError> {
    let unassigned = receipts.unassigned;
    let mut pools = BTreeMap::<&PoolNodeKey, PoolDemand>::new();
    for balance in unassigned {
        pools.entry(&balance.receipt.node).or_default();
    }
    let mut delayed = BTreeSet::new();
    for (i, order) in result.planned_orders.iter().enumerate() {
        let Some(pool) = pools.get_mut(order.node.as_ref()) else {
            continue;
        };
        pool.review_uncertain = true;
        if order
            .projected_available_date
            .is_none_or(|d| d > order.available_date)
        {
            delayed.insert(SupplyRef::Planned(PlannedOrderId::from_slot(i)));
        }
    }
    // A lot without free hours is late without a late input. Its needs can use a receipt
    // that is free.
    for message in &result.actions {
        if message.action_type == ActionType::CapacityDelay
            && let ActionTarget::PlannedOrder(id) = message.target
        {
            delayed.insert(SupplyRef::Planned(id));
        }
    }
    // Input delays can persist through firming and conversion.
    for receipt in &snapshot.supplies {
        if !matches!(
            receipt.supply_type,
            SupplyType::FirmPlannedOrder
                | SupplyType::WorkOrder
                | SupplyType::TransferAwaitingDispatch
        ) || !pools.contains_key(&receipt.node)
        {
            continue;
        }
        let key = SupplyRef::External {
            supply_type: receipt.supply_type,
            id: receipt.id.clone(),
        };
        if Timing::Existing(receipt).late_or_unknown(dates[&key]) {
            delayed.insert(key);
        }
    }
    let mut earliest = BTreeMap::new();
    for (position, row) in result.requirements.iter().enumerate() {
        let Some(input) = assignments.get(position) else {
            continue;
        };
        if !input.unassigned.is_zero()
            && let Some(pool) = pools.get_mut(row.node.as_ref())
        {
            pool.review_uncertain = true;
        }
        for &i in input.pegs {
            let peg = &result.peggings[i];
            let projected = peg_date(peg, dates);
            if !peg.hard()
                && (peg.late || projected == Projected::Unknown)
                && delayed.contains(peg.supply().as_ref())
            {
                pools
                    .entry(&row.node)
                    .or_default()
                    .late_pegs
                    .push((projected, peg.pegged_qty));
            }
            // An alternative does not cancel advice on the assigned receipt.
            if let (
                std::borrow::Cow::Borrowed(SupplyRef::External { supply_type, id }),
                Projected::On(available),
            ) = (peg.supply(), projected)
            {
                if *supply_type == SupplyType::TransferInTransit {
                    if available > row.need_date {
                        result.actions.push(ActionMessage {
                            node: (*row.node).clone(),
                            target: ActionTarget::Requirement(crate::ReqId::from_slot(position)),
                            action_type: ActionType::LateComponent,
                            scheduled_date: Some(available),
                            suggested_date: None,
                            scheduled_qty: Some(peg.pegged_qty),
                            suggested_qty: None,
                            reason: format!(
                                "The transfer arrives on {available}, {} days late.",
                                (available - row.need_date).num_days()
                            ),
                        });
                    }
                    continue;
                }
                let (need, _, reserved) = earliest.entry((*supply_type, id)).or_insert((
                    row.need_date,
                    available,
                    Decimal::ZERO,
                ));
                *need = (*need).min(row.need_date);
                if peg.hard() {
                    *reserved = qty::checked_add(*reserved, peg.pegged_qty)?;
                }
            }
        }
    }
    drop(assignments);
    let whole_items = snapshot.whole_items();
    // Decide which receipts must stay early before moving any receipts later.
    for group in unassigned.chunk_by(|a, b| a.receipt.node == b.receipt.node) {
        if let Some(pool) = pools.get_mut(&group[0].receipt.node)
            && !pool.late_pegs.is_empty()
        {
            find_alternatives(group, dates, &whole_items, pool)?;
        }
    }
    if earliest.is_empty() && pools.is_empty() {
        return Ok(());
    }
    let sources = ReceiptSources::new(snapshot);
    if !earliest.is_empty() {
        reschedule(
            &sources,
            calendars,
            earliest,
            receipts.kept_firm_orders,
            &mut margins,
            &mut pools,
            &mut result.actions,
        )?;
    }
    if !pools.is_empty() {
        classify(
            &sources,
            unassigned,
            dates,
            pools,
            &margins,
            &mut result.actions,
        )?;
    }
    Ok(())
}

fn receipt_route(supply_type: SupplyType) -> Option<SourceType> {
    match supply_type {
        SupplyType::PurchaseOrderLine | SupplyType::PurchaseOrderLineRelease => {
            Some(SourceType::Buy)
        }
        SupplyType::WorkOrder => Some(SourceType::Make),
        SupplyType::TransferAwaitingDispatch => Some(SourceType::Transfer),
        _ => None,
    }
}

struct ReceiptSources<'a> {
    snapshot: &'a PlanningSnapshot,
    by_receipt: BTreeMap<(SupplyType, &'a ExtKey), &'a ItemSource>,
}

impl<'a> ReceiptSources<'a> {
    fn new(snapshot: &'a PlanningSnapshot) -> Self {
        let mut routes = BTreeMap::<_, Vec<_>>::new();
        for source in snapshot.sources.iter().filter(|s| s.active) {
            routes
                .entry((
                    &source.item_id,
                    &source.site_location_id,
                    source.source_type,
                ))
                .or_default()
                .push(source);
        }
        // The same physical receipt governs both recommendations, even outside the horizon.
        let mut by_receipt = BTreeMap::new();
        for receipt in &snapshot.supplies {
            let Some(route) = receipt_route(receipt.supply_type) else {
                continue;
            };
            let Some(day) = net::physical_date(receipt) else {
                continue;
            };
            let node = &receipt.node;
            let Some(candidates) = routes.get(&(&node.item_id, &node.site_location_id, route))
            else {
                continue;
            };
            let mut matches = candidates.iter().copied().filter(|s| {
                s.effective_date.is_none_or(|start| start <= day)
                    && s.expiration_date.is_none_or(|end| day <= end)
                    && match route {
                        SourceType::Buy => s.vendor_id == receipt.vendor_id,
                        SourceType::Make => s.bom_id == receipt.bom_id,
                        SourceType::Transfer => {
                            s.src_site_location_id == receipt.src_site_location_id
                        }
                    }
            });
            if let Some(source) = matches.next()
                && matches.next().is_none()
            {
                by_receipt.insert((receipt.supply_type, &receipt.id), source);
            }
        }
        Self {
            snapshot,
            by_receipt,
        }
    }

    fn matching(&self, receipt: &SupplyOccurrence) -> Option<&'a ItemSource> {
        self.by_receipt
            .get(&(receipt.supply_type, &receipt.id))
            .copied()
    }
}

fn reschedule(
    sources: &ReceiptSources<'_>,
    calendars: &CalendarIndex<'_>,
    earliest: BTreeMap<(SupplyType, &ExtKey), (NaiveDate, NaiveDate, Decimal)>,
    kept_firm_orders: &BTreeSet<ExtKey>,
    margins: &mut BTreeMap<&PoolNodeKey, Margin>,
    pools: &mut BTreeMap<&PoolNodeKey, PoolDemand>,
    actions: &mut Vec<ActionMessage>,
) -> Result<(), PlanError> {
    let snapshot = sources.snapshot;
    let policies: BTreeMap<_, _> = snapshot
        .policies
        .iter()
        .map(|p| ((&p.item_id, &p.site_location_id), p))
        .collect();
    let mut receipts: Vec<_> = snapshot.supplies.iter().collect();
    receipts.sort_unstable_by_key(|s| (&s.durable_key, s.supply_type, &s.id));
    for receipt in receipts {
        // Firm planned orders are frozen. Only the undispatched leg of a transfer can move.
        // If a firm order is late only because of hours, MRP plans no other order for its
        // need, so it gets the message too.
        let kept = receipt.supply_type == SupplyType::FirmPlannedOrder
            && kept_firm_orders.contains(&receipt.id);
        let Some(&(need, available, reserved)) = earliest.get(&(receipt.supply_type, &receipt.id))
        else {
            continue;
        };
        let tolerance = receipt.material_due().filter(|&due| {
            due > need && (due - need).num_days() <= i64::from(snapshot.open_order_tolerance_days)
        });
        if let Some(due) = tolerance
            && available <= need
        {
            let days = (due - need).num_days();
            let reason = format!(
                "The MRP date is {days} days late for the need on {need}. The expected arrival is {available}."
            );
            actions.push(ActionMessage {
                node: receipt.node.clone(),
                target: net::receipt_target(receipt)?,
                action_type: ActionType::RescheduleIn,
                scheduled_date: Some(due),
                suggested_date: Some(need),
                scheduled_qty: Some(receipt.remaining_qty),
                suggested_qty: None,
                reason,
            });
            continue;
        }
        if available == need
            || (receipt_route(receipt.supply_type).is_none() && !kept && available <= need)
        {
            continue;
        }
        let Some((scheduled, suggested, netting_date)) =
            receipt_dates(receipt, sources, calendars, available, need)
        else {
            continue;
        };
        let node = &receipt.node;
        let policy = policies[&(&node.item_id, &node.site_location_id)];
        let shift = (suggested - scheduled).num_days();
        let action_type = if available > need
            && (tolerance.is_some()
                || receipt.revised_eta_date.is_some()
                || receipt.wanted_date.is_some()
                || shift < -i64::from(policy.reschedule_in_dampener_days))
        {
            ActionType::RescheduleIn
        } else if available < need && shift > i64::from(policy.reschedule_out_dampener_days) {
            let key = SupplyRef::External {
                supply_type: receipt.supply_type,
                id: receipt.id.clone(),
            };
            if pools
                .get(node)
                .is_some_and(|pool| pool.alternatives.contains_key(&key))
            {
                continue;
            }
            // Distant receipts support the floor only with their unused balance.
            let free = if netting_date <= snapshot.calc_horizon_date {
                qty::checked_sub(receipt.remaining_qty, reserved)?
            } else {
                margins
                    .get(node)
                    .and_then(|margin| margin.distant.get(&key))
                    .copied()
                    .unwrap_or_default()
            };
            if free > Decimal::ZERO
                && let Some(margin) = margins.get_mut(node)
            {
                // The rescheduled units can support the floor as soon as processing ends.
                let Ok(suggested_available) = calendars
                    .site(&node.site_location_id)
                    .and_then(|site| add_gr_days(&site, suggested, receipt.gr_processing_days))
                else {
                    continue;
                };
                let gap = available..suggested_available.max(available);
                if margin
                    .by_date
                    .range(gap.clone())
                    .any(|(_, &qty)| qty < free)
                {
                    continue;
                }
                for (_, qty) in margin.by_date.range_mut(gap) {
                    *qty = qty::checked_sub(*qty, free)?;
                }
                if let Some(pool) = pools.get_mut(node) {
                    pool.rescheduled_out.insert(key, suggested_available);
                }
            }
            ActionType::RescheduleOut
        } else {
            continue;
        };
        actions.push(ActionMessage {
            node: node.clone(),
            target: net::receipt_target(receipt)?,
            action_type,
            scheduled_date: Some(scheduled),
            suggested_date: Some(suggested),
            scheduled_qty: Some(receipt.remaining_qty),
            suggested_qty: None,
            reason: if available > need {
                let days = (available - need).num_days();
                format!("The order is {days} days late for the need on {need}. Receive by {suggested}.")
            } else {
                format!("The earliest assigned need is on {need}. Receive by {suggested} to allow for goods processing.")
            },
        });
    }
    Ok(())
}

// A receipt can still be reduced when its original route is no longer in use.
fn eligible_date(
    snapshot: &PlanningSnapshot,
    balance: &net::UnassignedReceipt<'_>,
    fence_days: u32,
) -> Option<NaiveDate> {
    let scheduled = balance.scheduled_date?;
    if balance.uncertain
        || balance.overdue
        || balance.receipt.started
        || scheduled > snapshot.display_horizon_date
        || (fence_days > 0
            && (scheduled - snapshot.snapshot_date).num_days() < i64::from(fence_days))
    {
        return None;
    }
    receipt_route(balance.receipt.supply_type)?;
    Some(scheduled)
}

// The yield of an order is fixed when it is created. The yield of its source
// can change later, but the order still needs its units started.
struct OrderYield {
    start: Decimal,
    good: Decimal,
    whole_units: bool,
}

impl OrderYield {
    fn new(receipt: &SupplyOccurrence, whole_units: bool) -> Result<Option<Self>, PlanError> {
        let Some(start) = receipt.start_qty.filter(|qty| *qty > Decimal::ZERO) else {
            return Ok(None);
        };
        let good = order_total(receipt, Decimal::ZERO)?;
        Ok((good > Decimal::ZERO && good != start).then_some(Self {
            start,
            good,
            whole_units,
        }))
    }

    // Both directions round like a new lot of the item.
    fn starts(&self, good: Decimal) -> Result<Decimal, PlanError> {
        let start = qty::ceil_ratio(good, self.start, self.good)?;
        Ok(if self.whole_units {
            start.ceil()
        } else {
            start
        })
    }

    fn good_units(&self, start: Decimal) -> Result<Decimal, PlanError> {
        let round = if self.whole_units {
            qty::floor_ratio
        } else {
            qty::ceil_ratio
        };
        round(start, self.good, self.start)
    }
}

fn order_total(receipt: &SupplyOccurrence, excess: Decimal) -> Result<Decimal, PlanError> {
    let in_horizon = qty::checked_sub(receipt.remaining_qty, excess)?;
    let needed = qty::checked_add(in_horizon, receipt.withheld_qty)?;
    qty::checked_add(receipt.received_qty, needed)
}

fn decreased_quantity(
    receipt: &SupplyOccurrence,
    excess: Decimal,
    source: Option<&ItemSource>,
    whole_units: bool,
) -> Result<Decimal, PlanError> {
    let order = OrderYield::new(receipt, whole_units)?;
    let mut total = order_total(receipt, excess)?;
    if let Some(order) = &order {
        total = order.starts(total)?;
    }
    if let Some(source) = source {
        total = total.max(source.min_order_qty);
        if let Some(multiple) = source.order_multiple {
            total = qty::ceil_to_multiple(total, multiple)?;
        }
    }
    if let Some(order) = &order {
        total = order.good_units(total)?;
    }
    qty::checked_sub(total, receipt.received_qty)
}

// The good units of a lot round up, so a lot can exceed its need by one millionth.
// Starting less would then not produce less than the whole order.
fn only_rounding(
    receipt: &SupplyOccurrence,
    unused: Decimal,
    whole_units: bool,
) -> Result<bool, PlanError> {
    let Some(order) = OrderYield::new(receipt, whole_units)? else {
        return Ok(false);
    };
    let needed = order_total(receipt, unused)?;
    Ok(order.good_units(order.starts(needed)?)? >= order.good)
}

// Keep the documented pool order even though the decision waits for projection.
fn classify(
    sources: &ReceiptSources<'_>,
    unassigned: &[net::UnassignedReceipt<'_>],
    dates: &Dates,
    mut pools: BTreeMap<&PoolNodeKey, PoolDemand>,
    margins: &BTreeMap<&PoolNodeKey, Margin>,
    actions: &mut Vec<ActionMessage>,
) -> Result<(), PlanError> {
    let snapshot = sources.snapshot;
    let policies: BTreeMap<_, _> = snapshot
        .policies
        .iter()
        .map(|p| ((&p.item_id, &p.site_location_id), p))
        .collect();
    let mut previous = std::mem::take(actions).into_iter();
    let mut copied = 0;
    for group in unassigned.chunk_by(|a, b| a.receipt.node == b.receipt.node) {
        let end = group[0].after_actions;
        actions.extend(previous.by_ref().take(end - copied));
        copied = end;
        let node = &group[0].receipt.node;
        let key = (&node.item_id, &node.site_location_id);
        let pool = pools.remove(node).unwrap_or_default();
        let margin = margins.get(node);
        let fence_days = policies[&key].planning_time_fence_days;
        let whole_units = policies[&key].whole_units;
        let quantities = receipt_quantities(group, dates, &pool, margin)?;
        let mut reviews = Vec::new();
        for (balance, (amount, excess)) in group.iter().zip(quantities) {
            let receipt = balance.receipt;
            if only_rounding(receipt, balance.quantity, whole_units)?
                || (!excess.is_zero() && only_rounding(receipt, excess, whole_units)?)
            {
                continue;
            }
            let item = &receipt.node.item_id.0;
            let (action_type, quantity, suggested_qty, reason) = if !amount.is_zero() {
                (
                    ActionType::ReviewDisplacedReceipt,
                    amount,
                    None,
                    format!(
                        "Review the receipt for item {item} as an alternative for {amount} units of late or uncertain supply."
                    ),
                )
            } else if balance.uncertain && pool.review_uncertain {
                (
                    ActionType::ReviewDisplacedReceipt,
                    balance.quantity,
                    None,
                    format!("The uncertain receipt for item {item} could not cover demand."),
                )
            } else if !excess.is_zero() {
                let date = eligible_date(snapshot, balance, fence_days);
                let remaining = receipt.remaining_qty;
                let (action, scheduled, suggested) = match date {
                    None => (ActionType::ExcessWithinHorizon, excess, None),
                    Some(_) if excess == remaining && receipt.withheld_qty.is_zero() => {
                        (ActionType::Cancel, remaining, Some(Decimal::ZERO))
                    }
                    Some(_) => {
                        let whole = qty::checked_add(remaining, receipt.withheld_qty)?;
                        let matching = sources.matching(receipt);
                        let suggested = decreased_quantity(receipt, excess, matching, whole_units)?;
                        if suggested >= whole {
                            continue;
                        }
                        (ActionType::DecreaseQty, whole, Some(suggested))
                    }
                };
                (
                    action,
                    scheduled,
                    suggested,
                    if let Some(margin) = margin
                        && (margin.protects_reorder_level || excess < balance.quantity)
                    {
                        let floor = match (margin.protects_reorder_level, margin.policy) {
                            (true, _) => "reorder level",
                            (false, SafetyStockPolicy::Soft) => "soft safety stock floor",
                            (false, SafetyStockPolicy::Hard) => "hard safety stock floor",
                        };
                        format!(
                            "Of the unassigned units for item {item}, {excess} exceed the {floor}."
                        )
                    } else {
                        format!("The receipt for item {item} has {excess} unassigned units.")
                    },
                )
            } else {
                continue;
            };
            let message = ActionMessage {
                node: receipt.node.clone(),
                target: net::receipt_target(receipt)?,
                action_type,
                scheduled_date: balance.scheduled_date,
                suggested_date: None,
                scheduled_qty: Some(quantity),
                suggested_qty,
                reason,
            };
            if action_type == ActionType::ReviewDisplacedReceipt {
                reviews.push(message);
            } else {
                actions.push(message);
            }
        }
        actions.append(&mut reviews);
    }
    actions.extend(previous);
    Ok(())
}

fn dated_receipt(
    balance: &net::UnassignedReceipt<'_>,
    dates: &Dates,
) -> Option<(SupplyRef, NaiveDate)> {
    // An uncertain receipt has no projected date. An overdue order has one, unless
    // an input has no reliable date.
    let key = SupplyRef::External {
        supply_type: balance.receipt.supply_type,
        id: balance.receipt.id.clone(),
    };
    let date = dates[&key].date()?;
    Some((key, date))
}

// For review only, Unknown sorts after every reliable dated receipt.
// Count each pegged unit once, without changing its assignment.
fn find_alternatives(
    group: &[net::UnassignedReceipt<'_>],
    dates: &Dates,
    whole_items: &BTreeSet<&ExtKey>,
    pool: &mut PoolDemand,
) -> Result<(), PlanError> {
    let late = &mut pool.late_pegs;
    let mut candidates = Vec::new();
    for (index, balance) in group.iter().enumerate() {
        let whole_units = whole_items.contains(&balance.receipt.node.item_id);
        if only_rounding(balance.receipt, balance.quantity, whole_units)? {
            continue;
        }
        if let Some((key, date)) = dated_receipt(balance, dates) {
            candidates.push((date, &balance.receipt.durable_key, index, key));
        }
    }
    candidates.sort_unstable();
    late.sort_unstable_by_key(|&(date, _)| date);
    let mut pegs = late.iter_mut().peekable();
    for (date, _, index, key) in candidates {
        let mut remaining = group[index].quantity;
        while !remaining.is_zero() {
            let Some((arrival, quantity)) = pegs.peek_mut() else {
                break;
            };
            if *arrival <= Projected::On(date) || quantity.is_zero() {
                pegs.next();
                continue;
            }
            let take = remaining.min(*quantity);
            *quantity = qty::checked_sub(*quantity, take)?;
            remaining = qty::checked_sub(remaining, take)?;
        }
        let amount = qty::checked_sub(group[index].quantity, remaining)?;
        if !amount.is_zero() {
            pool.alternatives.insert(key, amount);
        }
    }
    Ok(())
}

// Return the displaced and excess quantities in the original receipt order.
// Netting counts on an overdue order, even if a missing input hides its date, and
// orders no refill. Such an order covers what the receipts with a date leave open.
fn receipt_quantities(
    group: &[net::UnassignedReceipt<'_>],
    dates: &Dates,
    pool: &PoolDemand,
    margin: Option<&Margin>,
) -> Result<Vec<(Decimal, Decimal)>, PlanError> {
    let mut quantities: Vec<_> = group.iter().map(|b| (Decimal::ZERO, b.quantity)).collect();
    if pool.alternatives.is_empty() && margin.is_none() {
        return Ok(quantities);
    }
    let mut candidates = Vec::new();
    let mut without_date = Vec::new();
    for (index, balance) in group.iter().enumerate() {
        let Some((key, date)) = dated_receipt(balance, dates) else {
            if balance.overdue {
                without_date.push((balance.scheduled_date, &balance.receipt.durable_key, index));
            }
            continue;
        };
        if let Some(&amount) = pool.alternatives.get(&key) {
            quantities[index].0 = amount;
        } else if margin.is_some() {
            let start = pool.rescheduled_out.get(&key).copied().unwrap_or(date);
            candidates.push((start, &balance.receipt.durable_key, index));
        }
    }
    if let Some(margin) = margin {
        candidates.sort_unstable();
        let mut changes = margin.by_date.iter().rev().peekable();
        let mut spare = Decimal::MAX;
        for (date, _, index) in candidates.into_iter().rev() {
            while let Some((_, &balance)) = changes.next_if(|&(&day, _)| day >= date) {
                spare = spare.min(balance.max(Decimal::ZERO));
            }
            let excess = &mut quantities[index].1;
            *excess = (*excess).min(spare);
            spare = qty::checked_sub(spare, *excess)?;
        }
        without_date.sort_unstable();
        let last = margin.by_date.values().next_back().copied();
        let mut missing = -last.unwrap_or_default().min(Decimal::ZERO);
        for (_, _, index) in without_date {
            let excess = &mut quantities[index].1;
            let kept = missing.min(*excess);
            *excess = qty::checked_sub(*excess, kept)?;
            missing = qty::checked_sub(missing, kept)?;
        }
    }
    Ok(quantities)
}

/// A bounded calendar search can fail without invalidating settled coverage.
fn receipt_dates(
    receipt: &SupplyOccurrence,
    sources: &ReceiptSources<'_>,
    calendars: &CalendarIndex<'_>,
    available: NaiveDate,
    need: NaiveDate,
) -> Option<(NaiveDate, NaiveDate, NaiveDate)> {
    let snapshot_date = sources.snapshot.snapshot_date;
    let physical = net::physical_date(receipt)?;
    let site = calendars.site(&receipt.node.site_location_id).ok()?;
    let processing = receipt.gr_processing_days;
    // A delayed input can move the projected receipt past its original date.
    let nominal = net::receipt_timing(receipt, snapshot_date, calendars).ok()?;
    let scheduled = if nominal == Some(available) {
        physical
    } else {
        receipt_by(&site, available, processing).ok()?
    };
    let suggested = if receipt.supply_type == SupplyType::TransferAwaitingDispatch {
        let origin = receipt.src_site_location_id.as_ref()?;
        let route = calendars
            .transfer(origin, site, receipt.remaining_run_days?)
            .ok()?;
        let order = route.schedule(need, processing).ok()?;
        (order.available_date <= need).then_some(order.receipt_date)?
    } else if matches!(
        receipt.supply_type,
        SupplyType::PurchaseOrderLine | SupplyType::PurchaseOrderLineRelease
    ) && let Some(vendor) = sources
        .matching(receipt)
        .and_then(|s| s.vendor_calendar_id.as_ref())
    {
        // Advice for an existing purchase is independent of procurement lead time.
        let deadline = receipt_by(&site, need, processing).ok()?;
        let suggested = calendars
            .purchase(vendor, site, 0)
            .ok()?
            .purchase_advice(need, processing)
            .ok()?;
        // Recovery from Day 0 may improve a late receipt even if it misses the deadline.
        (suggested <= scheduled || suggested <= deadline).then_some(suggested)?
    } else {
        let deadline = receipt_by(&site, need, processing).ok()?;
        site.next_working_day(deadline.max(snapshot_date)).ok()?
    };
    Some((scheduled, suggested, nominal?))
}

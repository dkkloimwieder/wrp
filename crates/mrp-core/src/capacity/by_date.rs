//! Real dates and hours of all lots, the latest need first (section 4.3, "Hours by date").
//!
//! Netting already fixed the lots, their quantities, sources and pegs. A lot gets its
//! place when all lots that use it have theirs, so its real need date is known. Work
//! near Day 0 comes last and cannot change the place of a later lot.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

use chrono::NaiveDate;

use super::{Bookings, PlannedOrderLoad, Production, production::Place, rated_route};
use crate::{
    ActionMessage, ActionTarget, ActionType, CompactPlanningResult, EnabledSupply, ExtKey,
    ItemPlanningPolicy, ItemSource, PlanError, PlannedOrderId, PlanningSnapshot, PoolNodeKey,
    TriggerType,
    compact::{CapacityDelay, Order},
    error, graph,
    net::{self, ProjectionInputs},
    schedule::{CalendarIndex, Schedule},
    sourcing::sources_for,
};

type Site<'a> = (&'a ExtKey, &'a ExtKey);

struct Shop<'a> {
    snapshot: &'a PlanningSnapshot,
    calendars: &'a CalendarIndex<'a>,
    policies: BTreeMap<Site<'a>, &'a ItemPlanningPolicy>,
    sources: BTreeMap<Site<'a>, Vec<&'a ItemSource>>,
}

/// A lot that does not fit before its need.
struct Late {
    position: usize,
    need: NaiveDate,
    blocked: Vec<bool>,
}

/// Places every lot, then writes its dates, its hours and its messages.
///
/// # Errors
///
/// Returns an error for a date outside the calendars or for a link that forms a cycle.
pub(crate) fn run(
    snapshot: &PlanningSnapshot,
    calendars: &CalendarIndex<'_>,
    inputs: &mut ProjectionInputs<'_>,
    result: &mut CompactPlanningResult<'_>,
) -> Result<(), PlanError> {
    let Some(input) = &snapshot.capacity else {
        return Ok(());
    };
    let shop = Shop::new(snapshot, calendars);
    let lots = &inputs.lots;
    let count = lots.len();
    let mut links = std::mem::take(&mut inputs.links);
    links.sort_unstable();
    let mut waiting = vec![0_usize; count];
    for (_, lot) in &links {
        waiting[lot.slot()] += 1;
    }
    let mut needs: Vec<_> = lots.iter().map(|lot| lot.need).collect();
    let mut booked = inputs.existing.take().unwrap_or_default();
    let mut ready: Vec<_> = (0..count).filter(|&lot| waiting[lot] == 0).collect();
    let mut queue = BinaryHeap::new();
    let mut late = Vec::new();
    let mut placed = 0;
    loop {
        let (position, day) = if let Some(position) = ready.pop() {
            // A split can leave a lot without a need. It keeps the day of its group.
            let day = needs[position]
                .or_else(|| result.planned_orders[position].view(position).mrp_due_date)
                .unwrap_or(lots[position].place.first_day);
            let order = &result.planned_orders[position];
            if rated_route(snapshot, order.source).is_some() {
                let node = lots[position].node.as_ref();
                // Dated lots fill the latest shift from the end of the split.
                let tie = if snapshot.netting.present() {
                    position
                } else {
                    !position
                };
                let key = (&node.item_id, &node.site_location_id, tie, position);
                queue.push((day, Reverse(key)));
                continue;
            }
            // Lots without hours take their place at once, so the order of the lots
            // with hours depends only on dates and keys.
            let dates = shop.by_lead_time(order, day)?;
            result.planned_orders[position].set_schedule(dates);
            (position, day)
        } else if let Some((day, Reverse((_, _, _, position)))) = queue.pop() {
            (position, day)
        } else {
            break;
        };
        let order = &mut result.planned_orders[position];
        if let Some((_, route)) = rated_route(snapshot, order.source) {
            let buffer = if lots[position].direct {
                input.capacity_buffer_days
            } else {
                0
            };
            let Some(production) = shop.production(order, day, buffer)? else {
                return Err(error::internal_invariant("a rated lot has a production"));
            };
            match production.place(order.start_qty, &booked)? {
                Place::Booked(mut dates, rows) => {
                    if order.trigger_type() == TriggerType::RopTrigger {
                        dates.required_release_date =
                            production.site.next_working_day(snapshot.snapshot_date)?;
                    }
                    for row in rows {
                        let op = &route[row.index];
                        let id = &op.work_center_id;
                        booked.book(input, id, row.date, row.seconds, None, false)?;
                        result.planned_order_loads.push(PlannedOrderLoad {
                            planned_order_id: PlannedOrderId::from_slot(position),
                            bom_operation_id: op.bom_operation_id.clone(),
                            work_center_id: id.clone(),
                            load_date: row.date,
                            load_s: row.seconds,
                        });
                    }
                    order.set_schedule(dates);
                }
                Place::Late(blocked) => {
                    let (mut dates, fits) = production.alone(order.start_qty)?;
                    if !fits {
                        dates.required_release_date = shop.required_release(order, day)?;
                        dates.past_due = dates.required_release_date < snapshot.snapshot_date;
                    }
                    order.set_schedule(dates);
                    late.push(Late {
                        position,
                        need: day,
                        blocked,
                    });
                }
            }
        }
        placed += 1;
        let release = result.planned_orders[position].release_date;
        let id = PlannedOrderId::from_slot(position);
        let start = links.partition_point(|(parent, _)| *parent < id);
        for (_, lot) in links[start..]
            .iter()
            .take_while(|(parent, _)| *parent == id)
        {
            let lot = lot.slot();
            needs[lot] = Some(needs[lot].map_or(release, |need| need.min(release)));
            waiting[lot] -= 1;
            if waiting[lot] == 0 {
                ready.push(lot);
            }
        }
    }
    if placed != count {
        return Err(error::internal_invariant(
            "planned lots cannot wait for each other in a cycle",
        ));
    }
    drop(links);
    result.capacity_loads = booked.totals(input, snapshot.snapshot_date)?;
    for (id, &seconds) in &input.past_open_s {
        booked.book(input, id, snapshot.snapshot_date, seconds, None, true)?;
    }
    let delays = finish(&shop, inputs, late, &booked, result)?;
    result.planned_order_loads.sort_unstable_by(|a, b| {
        (a.planned_order_id, &a.bom_operation_id, a.load_date).cmp(&(
            b.planned_order_id,
            &b.bom_operation_id,
            b.load_date,
        ))
    });
    move_needs(result);
    add_messages(inputs, delays, result);
    Ok(())
}

impl<'a> Shop<'a> {
    fn new(snapshot: &'a PlanningSnapshot, calendars: &'a CalendarIndex<'a>) -> Self {
        let policies = snapshot.policies.iter();
        let mut sources = BTreeMap::<_, Vec<_>>::new();
        for source in &snapshot.sources {
            if source.active && graph::intersects_horizon(source, snapshot) {
                let key = (&source.item_id, &source.site_location_id);
                sources.entry(key).or_default().push(source);
            }
        }
        Self {
            snapshot,
            calendars,
            policies: policies
                .map(|p| ((&p.item_id, &p.site_location_id), p))
                .collect(),
            sources,
        }
    }

    fn policy(&self, node: &PoolNodeKey) -> &'a ItemPlanningPolicy {
        self.policies[&(&node.item_id, &node.site_location_id)]
    }

    // In a gap between two sources, the lot takes the day of the source choice.
    fn schedule_day(&self, order: &Order<'_>, need: NaiveDate) -> NaiveDate {
        let node = &order.node;
        let sources = &self.sources[&(&node.item_id, &node.site_location_id)];
        let (day, _) = sources_for(sources, need, self.snapshot);
        let start = self.snapshot.snapshot_date;
        if day == need.clamp(start, self.snapshot.calc_horizon_date) {
            need
        } else {
            day
        }
    }

    fn by_lead_time(&self, order: &Order<'_>, need: NaiveDate) -> Result<Schedule, PlanError> {
        let day = self.schedule_day(order, need);
        let policy = self.policy(&order.node);
        let trigger = order.trigger_type();
        let (source, units) = (order.source, order.start_qty);
        let schedule = self
            .calendars
            .lot(source, policy, trigger, day, units, true)?;
        self.calendars
            .order_early(source, policy, trigger, day, units, schedule)
    }

    fn production(
        &self,
        order: &Order<'_>,
        need: NaiveDate,
        buffer_days: u32,
    ) -> Result<Option<Production<'a>>, PlanError> {
        let Some((input, route)) = rated_route(self.snapshot, order.source) else {
            return Ok(None);
        };
        Ok(Some(Production {
            input,
            route,
            snapshot: self.snapshot,
            policy: self.policy(&order.node),
            site: self.calendars.site(&order.node.site_location_id)?,
            day: self.schedule_day(order, need),
            trigger: order.trigger_type(),
            need,
            buffer_days,
        }))
    }

    // Lead time back from the need, for a lot that is late even without other work.
    fn required_release(&self, order: &Order<'_>, need: NaiveDate) -> Result<NaiveDate, PlanError> {
        let day = self.schedule_day(order, need);
        let gr = self.policy(&order.node).gr_processing_days;
        let route = self.calendars.for_quantity(order.source, order.start_qty)?;
        if order.trigger_type() == TriggerType::MrpShortage {
            return route.backward(day, gr);
        }
        let site = self.calendars.site(&order.node.site_location_id)?;
        let today = site.next_working_day(self.snapshot.snapshot_date)?;
        if day <= today {
            return Ok(today);
        }
        Ok(today.max(route.backward(day, gr)?))
    }
}

// All other lots have their hours now, so the finish of a late lot does not change
// when one of them becomes real.
fn finish(
    shop: &Shop<'_>,
    inputs: &ProjectionInputs<'_>,
    mut late: Vec<Late>,
    booked: &Bookings,
    result: &mut CompactPlanningResult<'_>,
) -> Result<BTreeMap<usize, ActionMessage>, PlanError> {
    late.sort_unstable_by_key(|row| row.position);
    let mut trials = BTreeMap::<_, Bookings>::new();
    let mut delays = BTreeMap::new();
    for mut row in late {
        let lot = &inputs.lots[row.position];
        let group = (&lot.node, lot.place.first_day, lot.place.trigger_type);
        let trial = trials.entry(group).or_default();
        let order = &mut result.planned_orders[row.position];
        let Some(production) = shop.production(order, row.need, 0)? else {
            continue;
        };
        let (alone, _) = production.alone(order.start_qty)?;
        let release = order.release_date;
        let (receipt, available) =
            production.finish(order.start_qty, release, booked, trial, &mut row.blocked)?;
        order.set_finish(receipt, available);
        if row.blocked.contains(&true) && available > row.need && available > alone.available_date {
            let message = ActionMessage {
                node: order.node.as_ref().clone(),
                target: ActionTarget::PlannedOrder(PlannedOrderId::from_slot(row.position)),
                action_type: ActionType::CapacityDelay,
                scheduled_date: Some(available),
                suggested_date: Some(alone.available_date),
                scheduled_qty: Some(order.quantity()),
                suggested_qty: None,
                reason: production.delay_reason(&row.blocked),
            };
            delays.insert(row.position, message);
            let days = available.signed_duration_since(alone.available_date);
            if let Some(work_center_id) = production.first_blocked(&row.blocked) {
                result.capacity_delays.push(CapacityDelay {
                    planned_order_id: PlannedOrderId::from_slot(row.position),
                    days: u32::try_from(days.num_days()).unwrap_or_default(),
                    work_center_id: work_center_id.clone(),
                });
            }
        }
    }
    Ok(delays)
}

// The parts of a lot are needed at its real release.
fn move_needs(result: &mut CompactPlanningResult<'_>) {
    for position in 0..result.requirements.len() {
        let row = &result.requirements[position];
        if let Some(EnabledSupply::PlannedOrder(id)) = row.enabled().as_deref() {
            let release = result.planned_orders[id.slot()].release_date;
            result.requirements[position].need_date = release;
        }
    }
    for action in &mut result.actions {
        if let ActionTarget::Requirement(id) = action.target
            && action.scheduled_date.is_some()
        {
            action.scheduled_date = Some(result.requirements[id.slot()].need_date);
        }
    }
}

// Each pool keeps the order of its messages: past due releases, then delays.
fn add_messages(
    inputs: &mut ProjectionInputs<'_>,
    mut delays: BTreeMap<usize, ActionMessage>,
    result: &mut CompactPlanningResult<'_>,
) {
    let mut old = std::mem::take(&mut result.actions).into_iter();
    let mut taken = 0;
    let mut added = 0;
    let mut receipt = 0;
    for pool in std::mem::take(&mut inputs.lot_messages) {
        result
            .actions
            .extend(old.by_ref().take(pool.action - taken));
        taken = pool.action;
        for row in &mut inputs.receipts[receipt..pool.receipt] {
            row.after_actions += added;
        }
        receipt = pool.receipt;
        let before = result.actions.len();
        for position in pool.orders.clone() {
            let order = result.planned_orders[position].view(position);
            if order.past_due {
                let message = net::past_due_message(&order);
                result.actions.push(message);
            }
        }
        for position in pool.orders {
            result.actions.extend(delays.remove(&position));
        }
        added += result.actions.len() - before;
    }
    result.actions.extend(old);
    for row in &mut inputs.receipts[receipt..] {
        row.after_actions += added;
    }
}

//! Chronological assignment and replenishment (section 4.3, item 4).

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use chrono::NaiveDate;
use rust_decimal::Decimal;

use super::{
    PlanRows, PlanState,
    places::Place,
    state::{PoolState, SupplyBalance, raise_lot},
};
use crate::{
    DemandRef, EnabledSupply, ExtKey, ItemPlanningPolicy, ItemSource, LotSizingRule, NodeKey,
    OrderType, Pegging, PeggingType, PlanError, PlannedOrder, PlannedOrderId, PlanningSnapshot,
    PoolNodeKey, Requirement, SourceType, SupplyOccurrence, SupplyRef, TriggerType,
    capacity::{Bookings, Production, rated_route},
    error,
    lot_sizing::{self, Lot, LotBounds, ReorderTarget, StartQty},
    qty,
    schedule::{CalendarIndex, Schedule},
    sourcing::{Timing, choose, sources_for},
};

/// Prepare lot limits once per source and share them across this node's pools.
#[derive(Debug)]
pub(super) struct Routes<'a> {
    snapshot: &'a PlanningSnapshot,
    node: &'a NodeKey,
    policy: &'a ItemPlanningPolicy,
    sources: &'a [&'a ItemSource],
    by_id: BTreeMap<&'a ExtKey, Replenishment<'a>>,
}

type ScheduledLot = (Lot, Schedule);
type ScheduledLots = Vec<ScheduledLot>;

// The full need is covered only when the last split is available.
fn latest_available(lots: &[ScheduledLot]) -> Result<NaiveDate, PlanError> {
    lots.iter()
        .map(|(_, schedule)| schedule.available_date)
        .max()
        .ok_or_else(|| error::internal_invariant("a positive order target must produce a lot"))
}

#[derive(Clone, Copy)]
struct TargetDay {
    need: NaiveDate,
    schedule: NaiveDate,
}

impl Routes<'_> {
    /// Returns the dates of a lot for a need, without other work.
    pub(super) fn lot_schedule(
        &self,
        order: &PlannedOrder,
        need: NaiveDate,
    ) -> Result<Schedule, PlanError> {
        let (day, _) = self.for_schedule(need);
        self.by_id[&order.item_source_id].schedule(order.trigger_type, day, order.start_qty)
    }

    /// Returns the latest release of an open order for a need, without other work.
    ///
    /// None if MRP does not know the source of the order, or if no day between its start and
    /// the need is right. The order then keeps its real dates, so a gap in a calendar or a
    /// number out of range does not stop the plan.
    pub(super) fn plan_release(
        &self,
        order: &SupplyOccurrence,
        need: NaiveDate,
    ) -> Option<NaiveDate> {
        let route = self.by_id.values().find(|route| {
            let source = route.source;
            match (&order.item_source_id, source.source_type) {
                (Some(id), _) => source.id == *id,
                (None, SourceType::Make) => order.bom_id.is_some() && source.bom_id == order.bom_id,
                (None, SourceType::Transfer) => {
                    order.src_site_location_id.is_some()
                        && source.src_site_location_id == order.src_site_location_id
                }
                (None, SourceType::Buy) => false,
            }
        })?;
        let good = qty::checked_add(order.received_qty, order.remaining_qty);
        let units = match order.start_qty {
            Some(units) => units,
            None => qty::checked_add(good.ok()?, order.withheld_qty).ok()?,
        };
        let day = TargetDay {
            need,
            schedule: need,
        };
        if let Some(production) = route.production(TriggerType::MrpShortage, day).ok()? {
            return production.latest_release(units, order.start_date?).ok()?;
        }
        // An order without hours of its own starts earlier only because its need moved.
        if order.available_date? >= need {
            return None;
        }
        let days = route.calendars.for_quantity(route.source, units).ok()?;
        days.backward(need, order.gr_processing_days).ok()
    }

    fn for_schedule(&self, day: NaiveDate) -> (TargetDay, Vec<&ItemSource>) {
        let (choice_day, sources) = sources_for(self.sources, day, self.snapshot);
        // Only a gap changes the schedule. Clamping a past or retained need
        // to the calculation interval alone changes just the source lookup.
        let start = self.snapshot.snapshot_date;
        let schedule_day = if choice_day == day.clamp(start, self.snapshot.calc_horizon_date) {
            day
        } else {
            choice_day
        };
        (
            TargetDay {
                need: day,
                schedule: schedule_day,
            },
            sources,
        )
    }

    // Only reject an unavoidable count. Source selection and a shorter POQ
    // window can discard larger trials, and neither spends any rows.
    fn check_split(
        &self,
        rows: &PlanRows,
        sources: &[&ItemSource],
        target: ReorderTarget,
    ) -> Result<(), PlanError> {
        let Some(limit) = rows.limit else {
            return Ok(());
        };
        let fixed = if self.policy.lot_sizing_rule == LotSizingRule::Foq {
            Some(StartQty::new(self.policy.fixed_order_qty.ok_or_else(
                || error::internal_invariant("validated FOQ policy must have a fixed quantity"),
            )?))
        } else {
            None
        };
        for source in sources {
            let bounds = self.by_id[&source.id].bounds;
            if bounds.count_for(target, fixed)? <= rows.remaining {
                return Ok(());
            }
        }
        Err(error::plan_row_limit_exceeded(limit))
    }

    fn on(
        &self,
        trigger: &Trigger<'_>,
        pool: &PoolState<'_>,
        rows: &PlanRows,
    ) -> Result<(&ItemSource, ScheduledLots), PlanError> {
        let (day, mut sources) = self.for_schedule(trigger.day);
        if let Some(last) = trigger.last_choice {
            sources.retain(|source| source.valid_on(last));
        }
        self.check_split(rows, &sources, trigger.target)?;
        let schedule = |route: &Replenishment<'_>, sizes| {
            route.schedule_lots(trigger.trigger_type, day, sizes)
        };
        let select = |request: &Trigger<'_>| {
            let mut candidates = Vec::with_capacity(sources.len());
            for &source in &sources {
                let route = &self.by_id[&source.id];
                let (sizes, _) = route.lots(request, pool, None)?;
                let lots = schedule(route, sizes)?;
                let mut available = latest_available(&lots)?;
                let real = self.real_units(request, pool)?;
                if !real.is_zero() {
                    // The plan that made these orders saw one longer period.
                    let units = lots
                        .iter()
                        .try_fold(real, |sum, (lot, _)| qty::checked_add(sum, lot.good))?;
                    let sizes = route.split_target(units)?;
                    available = available.max(latest_available(&schedule(route, sizes)?)?);
                }
                candidates.push((source, (lots, available, source.source_type)));
            }
            choose(candidates, |(lots, available, ty)| {
                Some(self.timing(request, lots, *available, *ty))
            })
            .ok_or_else(|| error::missing_route(self.node.clone(), day.schedule, Box::new([])))
        };
        let (source, (mut lots, available, _)) = select(trigger)?;
        if self.policy.lot_sizing_rule != LotSizingRule::Poq || available <= trigger.day {
            return Ok((source, lots));
        }

        let first_cutoff = match trigger.cutoff {
            Some(date) => date,
            None => self.attainable_day(trigger.trigger_type, trigger.day, trigger.need()?)?,
        };
        // Shorten the chosen window on the same source before checking the trigger alone.
        if let Some(next) = trigger.following.first()
            && next.need_date < available
        {
            let route = &self.by_id[&source.id];
            let (sizes, shortened_cutoff) =
                route.lots(trigger, pool, Some((self, available, first_cutoff)))?;
            if let Some(cutoff) = shortened_cutoff {
                // Rounding may preserve the quantities even when the last sale drops out.
                if sizes.iter().ne(lots.iter().map(|(size, _)| size)) {
                    lots = schedule(route, sizes)?;
                }
                if latest_available(&lots)? > cutoff {
                    let target = qty::checked_add(trigger.need()?, trigger.floor)?;
                    let sizes = route.split_target(target)?;
                    lots = schedule(route, sizes)?;
                }
            }
        }
        // If the final lots still miss the trigger, compare all sources for its target alone.
        let available = latest_available(&lots)?;
        if available > first_cutoff && available > trigger.day {
            let (source, (lots, _, _)) = select(&Trigger {
                following: &[],
                floor: Decimal::ZERO,
                counted: trigger.counted.clone(),
                ..*trigger
            })?;
            return Ok((source, lots));
        }
        Ok((source, lots))
    }

    // Units of real orders in the period of a lot. A period that was too long must stay
    // too long after a part of it became real.
    fn real_units(
        &self,
        trigger: &Trigger<'_>,
        pool: &PoolState<'_>,
    ) -> Result<Decimal, PlanError> {
        if self.policy.lot_sizing_rule != LotSizingRule::Poq || trigger.following.is_empty() {
            return Ok(Decimal::ZERO);
        }
        let days = i64::from(self.policy.period_order_days.unwrap_or(0));
        let period = 0..days;
        pool.real_units
            .iter()
            .filter(|(date, _)| period.contains(&(*date - trigger.day).num_days()))
            .try_fold(Decimal::ZERO, |sum, (_, units)| {
                qty::checked_add(sum, *units)
            })
    }

    fn timing(
        &self,
        trigger: &Trigger<'_>,
        lots: &[ScheduledLot],
        available: NaiveDate,
        ty: SourceType,
    ) -> Timing {
        if trigger.trigger_type == TriggerType::RopTrigger {
            return Timing::Reorder(available);
        }
        if self.snapshot.capacity.is_some() && ty == SourceType::Make {
            return if available <= trigger.day {
                Timing::OnTime(available)
            } else {
                Timing::Late(available)
            };
        }
        // A refill can release at the fence and still miss the day stock falls short.
        if trigger.trigger_type == TriggerType::SafetyStockRefill && available > trigger.day {
            return Timing::Late(available);
        }
        let start = self.snapshot.snapshot_date;
        let fence = i64::from(self.policy.planning_time_fence_days);
        if lots
            .iter()
            .all(|(_, schedule)| (schedule.required_release_date - start).num_days() >= fence)
        {
            Timing::OnTime(available)
        } else {
            Timing::Late(available)
        }
    }

    fn attainable_day(
        &self,
        trigger: TriggerType,
        day: NaiveDate,
        quantity: Decimal,
    ) -> Result<NaiveDate, PlanError> {
        let (day, sources) = self.for_schedule(day);
        self.earliest(trigger, day, quantity, &sources)
    }

    fn earliest(
        &self,
        trigger: TriggerType,
        day: TargetDay,
        quantity: Decimal,
        sources: &[&ItemSource],
    ) -> Result<NaiveDate, PlanError> {
        let mut earliest = None;
        for source in sources {
            let route = &self.by_id[&source.id];
            let sizes = route.trial(quantity)?;
            let lots = route.schedule_lots(trigger, day, sizes)?;
            let available = latest_available(&lots)?;
            if earliest.is_none_or(|date| available < date) {
                earliest = Some(available);
            }
        }
        earliest.ok_or_else(|| error::missing_route(self.node.clone(), day.schedule, Box::new([])))
    }

    // Like the attainable day of a refill, but in the hours that existing orders leave.
    fn day_beside(
        &self,
        existing: &Bookings,
        day: NaiveDate,
        quantity: Decimal,
    ) -> Result<NaiveDate, PlanError> {
        let trigger = TriggerType::SafetyStockRefill;
        let (target, sources) = self.for_schedule(day);
        let mut earliest = NaiveDate::MAX;
        for source in sources {
            let route = &self.by_id[&source.id];
            for lot in route.trial(quantity)? {
                let available = match route.production(trigger, target)? {
                    Some(production) => production.available_beside(lot.start, existing)?,
                    None => route.schedule(trigger, target, lot.start)?.available_date,
                };
                earliest = earliest.min(available);
            }
        }
        Ok(earliest)
    }

    /// Whether each shortage of the item gets a lot of its own.
    pub(super) fn plans_by_need(&self) -> bool {
        self.policy.mrp_enabled()
    }

    /// Whether each new lot is a purchase, so its lead time is all that it waits for.
    pub(super) fn all_bought(&self) -> bool {
        let mut types = self.sources.iter().map(|source| source.source_type);
        types.all(|source_type| source_type == SourceType::Buy)
    }

    /// Returns the days of one group of needs, or 0 if each need gets a lot of its own.
    pub(super) fn group_days(&self) -> i64 {
        let days = self.policy.combine_days;
        i64::from(if self.policy.combines_needs() {
            days
        } else {
            0
        })
    }

    /// Returns the last day of a receipt that replaces a refill of the safety stock.
    pub(super) fn first_refill(&self, today: NaiveDate, units: Decimal) -> Option<NaiveDate> {
        self.attainable_day(TriggerType::SafetyStockRefill, today, units)
            .ok()
    }

    /// Returns the first day on which a new lot can serve a need, or none without a source.
    pub(super) fn first_new_lot(&self, need: NaiveDate, units: Decimal) -> Option<NaiveDate> {
        self.attainable_day(TriggerType::MrpShortage, need, units)
            .ok()
    }

    pub(super) fn source(&self, id: &ExtKey) -> &ItemSource {
        self.by_id[id].source
    }
}

/// The selected route and legal lot sizes for one source.
#[derive(Debug)]
struct Replenishment<'a> {
    source: &'a ItemSource,
    sources: &'a [&'a ItemSource],
    snapshot: &'a PlanningSnapshot,
    calendars: &'a CalendarIndex<'a>,
    bounds: LotBounds,
    policy: &'a ItemPlanningPolicy,
    intercompany: bool,
}

/// Prepare routes for orders triggered by demand, a reorder point or safety stock.
pub(super) fn replenishment<'a>(
    snapshot: &'a PlanningSnapshot,
    node: &'a NodeKey,
    policy: &'a ItemPlanningPolicy,
    sources: &'a [&'a ItemSource],
    calendars: &'a CalendarIndex<'a>,
    subsidiaries: &BTreeMap<&ExtKey, &ExtKey>,
) -> Result<Option<Routes<'a>>, PlanError> {
    // Engineering holds allow only existing supply, even with an active MRP source.
    if !policy.replenishes_stock() {
        return Ok(None);
    }
    let mut by_id = BTreeMap::new();
    for &source in sources {
        let intercompany = source
            .src_site_location_id
            .as_ref()
            .is_some_and(|origin| subsidiaries[origin] != subsidiaries[&source.site_location_id]);
        by_id.insert(
            &source.id,
            Replenishment {
                source,
                sources,
                snapshot,
                calendars,
                bounds: lot_sizing::validate(source)?,
                policy,
                intercompany,
            },
        );
    }
    Ok(Some(Routes {
        snapshot,
        node,
        policy,
        sources,
        by_id,
    }))
}

/// Assign free supply in need order, replenishing individual shortages only for MRP.
pub(super) fn run(
    plan: &mut PlanState<'_>,
    pool: &mut PoolState<'_>,
    requirements: Range<usize>,
    routes: Option<&Routes<'_>>,
    floor: Option<&PoolNodeKey>,
) -> Result<(), PlanError> {
    // Match the separate queue after hard reservations. The ordinary queue
    // and POQ lookahead then see only the unmet part of each retained need.
    if !pool.future_inputs.is_empty() && !pool.beyond_horizon.is_empty() {
        for requirement in &plan.result.requirements[requirements.clone()] {
            if !pool.future_inputs.contains(&requirement.id) {
                continue;
            }
            let mut need = Need {
                requirement,
                refills_before: requirement.need_date,
                open: pool.open_qty[&requirement.id],
                pegs: &mut plan.result.peggings,
                retained_orders: &mut plan.retained_orders,
            };
            need.consume(pool, SupplyPass::Beyond(requirement.need_date))?;
            pool.open_qty.insert(requirement.id, need.open);
        }
    }
    // ROP alone controls orders at a reorder-point node, even with a hard floor.
    let routes = routes.filter(|r| r.policy.mrp_enabled());
    let refill = routes.zip(floor);
    // Snapshot and requirement days always need a check. Other days depend
    // on the balances left in the expiring lots after earlier needs.
    let mut refill_days = BTreeMap::new();
    if refill.is_some() {
        refill_days.insert(plan.snapshot_date, Vec::new());
        for key in &pool.queue {
            // Expiring lots come first, in expiry order.
            let Some(day) = pool.supplies[key]
                .last_usable_date
                .and_then(|last| last.succ_opt())
            else {
                break;
            };
            if day > plan.calc_horizon_date {
                break;
            }
            refill_days.entry(day).or_default().push(key.clone());
        }
    }
    let groups = routes.filter(|r| r.policy.combines_needs());
    let with_capacity = routes.filter(|r| r.snapshot.capacity.is_some());
    let mut served = None;
    if routes.is_some() {
        serve_group(
            plan,
            pool,
            requirements.clone(),
            plan.snapshot_date,
            &mut served,
        )?;
    }
    for i in requirements.clone() {
        let date = plan.result.requirements[i].need_date;
        // Give all requirements due through that day first claim on the free stock.
        if let Some((routes, node)) = refill {
            while let Some(entry) = refill_days.first_entry()
                && *entry.key() < date
            {
                let (day, lots) = entry.remove_entry();
                if refill_due(pool, &lots) {
                    routes.refill(plan, pool, node, day, i..requirements.end)?;
                }
            }
            refill_days.insert(date.max(plan.snapshot_date), Vec::new());
        }
        if routes.is_some() {
            serve_group(plan, pool, i..requirements.end, date, &mut served)?;
        }
        let result = &mut plan.result;
        let requirement = &result.requirements[i];
        let mut need = Need {
            requirement,
            refills_before: date.max(plan.snapshot_date),
            open: pool.open_qty[&requirement.id],
            pegs: &mut result.peggings,
            retained_orders: &mut plan.retained_orders,
        };
        if need.open.is_zero() {
            continue;
        }
        // Inputs of newly planned parents can fall beyond the horizon without
        // being retained inputs. Count both queues before trying the open gap.
        let distant_on_time = with_capacity.is_some()
            && date > plan.calc_horizon_date
            && !pool.beyond_horizon.is_empty();
        if groups.is_some() || distant_on_time {
            need.consume(pool, SupplyPass::Through(date.max(plan.snapshot_date)))?;
            if distant_on_time && !need.open.is_zero() {
                need.consume(pool, SupplyPass::Beyond(date))?;
            }
        }
        if let Some(routes) = groups {
            pool.open_qty.insert(requirement.id, need.open);
            if !need.open.is_zero() {
                let floor = floor.map_or(Decimal::ZERO, |_| routes.policy.safety_stock_qty);
                routes.group(plan, pool, i..requirements.end, floor)?;
            }
            continue;
        }
        let mut cutoff = need.consume(pool, SupplyPass::Free(routes))?;
        if !need.open.is_zero()
            && let Some(routes) = with_capacity
            && !pool.beyond_horizon.is_empty()
        {
            // The first late ordinary receipt fixes the cutoff before it reduces
            // the gap. Otherwise only on-time supply has been taken so far.
            let day = match cutoff {
                Some(day) => day,
                None => routes.attainable_day(TriggerType::MrpShortage, date, need.open)?,
            };
            need.consume(pool, SupplyPass::Beyond(day))?;
            cutoff = Some(day);
        }
        if !need.open.is_zero()
            && let Some(routes) = routes
        {
            let first = plan.rows.next_order;
            routes.plan_lots(
                Trigger {
                    node: &requirement.node,
                    trigger_type: TriggerType::MrpShortage,
                    day: date,
                    last_need: date,
                    target: ReorderTarget::Good(need.open),
                    cutoff,
                    floor: floor.map_or(Decimal::ZERO, |_| routes.policy.safety_stock_qty),
                    following: &result.requirements[i + 1..requirements.end],
                    last_choice: None,
                    counted: BTreeSet::new(),
                },
                pool,
                &mut plan.rows,
                &mut result.planned_orders,
                &mut plan.places,
            )?;
            need.consume(pool, SupplyPass::NewLots(first))?;
            if !need.open.is_zero() {
                return Err(error::internal_invariant(
                    "lot split must cover the entire shortage",
                ));
            }
        }
        pool.open_qty.insert(requirement.id, need.open);
    }
    if let Some((routes, node)) = refill {
        for (day, lots) in refill_days {
            if refill_due(pool, &lots) {
                routes.refill(plan, pool, node, day, requirements.end..requirements.end)?;
            }
        }
    }
    Ok(())
}

// Gives the real orders of a group to all needs of the group at once. The plan that
// made the orders did this too, before any later check of the safety stock.
//
// An order can come after a need for which that plan made it. So each need can take
// the units that come until the last order of the group. Without this, a later need of
// the group takes them, and MRP orders the missing units again in each plan.
fn serve_group(
    plan: &mut PlanState<'_>,
    pool: &mut PoolState<'_>,
    rows: Range<usize>,
    day: NaiveDate,
    served: &mut Option<NaiveDate>,
) -> Result<(), PlanError> {
    let Some((first_day, end)) = pool.real_group(day.max(plan.snapshot_date)) else {
        return Ok(());
    };
    if served.replace(first_day) == Some(first_day) {
        return Ok(());
    }
    let of_group = |key: &&SupplyRef| {
        // An order that comes earlier than planned has its free units in an own part.
        let order = &pool.supplies[pool.free_parts.get(*key).unwrap_or(*key)];
        order.receipt.is_some()
            && order.place.is_some_and(|place| {
                place.trigger_type == TriggerType::MrpShortage && place.first_day == first_day
            })
    };
    let orders = pool.queue.iter().filter(of_group);
    let last = orders
        .filter_map(|key| pool.supplies[key].netting_date)
        .max();
    for requirement in &plan.result.requirements[rows] {
        let date = requirement.need_date.max(plan.snapshot_date);
        if date >= end {
            break;
        }
        let mut need = Need {
            requirement,
            refills_before: first_day,
            open: pool.open_qty[&requirement.id],
            pegs: &mut plan.result.peggings,
            retained_orders: &mut plan.retained_orders,
        };
        let through = last.map_or(date, |last| last.max(date));
        need.consume(pool, SupplyPass::Through(through))?;
        pool.open_qty.insert(requirement.id, need.open);
    }
    Ok(())
}

impl Routes<'_> {
    // The first shortage has exhausted all free supply through the group day.
    fn group(
        &self,
        plan: &mut PlanState<'_>,
        pool: &mut PoolState<'_>,
        rows: Range<usize>,
        floor: Decimal,
    ) -> Result<(), PlanError> {
        let needs = &plan.result.requirements[rows.clone()];
        let first = &needs[0];
        let day = first.need_date.max(plan.snapshot_date);
        // After a real order brought too few units, the next group must keep its start.
        let limit = pool.group_limit(day);
        let (schedule_day, mut sources) = self.for_schedule(first.need_date);
        let mut quantity = pool.open_qty[&first.id];
        let mut end = 1;
        let mut last_choice = None;
        for row in &needs[1..] {
            if first.need_date < plan.snapshot_date && first.need_date != row.need_date
                || (row.need_date.max(plan.snapshot_date) - day).num_days()
                    >= i64::from(self.policy.combine_days)
                || limit.is_some_and(|end| row.need_date >= end)
            {
                break;
            }
            let open = pool.open_qty[&row.id];
            if open.is_zero() {
                end += 1;
                continue;
            }
            // Choice days are chronological. Each source has one validity interval.
            let (choice, _) = sources_for(self.sources, row.need_date, self.snapshot);
            let total = qty::checked_add(quantity, open)?;
            let target = if self.policy.lot_sizing_rule == LotSizingRule::Poq {
                qty::checked_add(total, floor)?
            } else {
                total
            };
            let mut fits = false;
            for source in sources.iter().filter(|s| s.valid_on(choice)) {
                let bounds = self.by_id[&source.id].bounds;
                fits = bounds.fits(target)?;
                if !fits {
                    break;
                }
            }
            if !fits {
                break;
            }
            sources.retain(|s| s.valid_on(choice));
            last_choice = Some(choice);
            quantity = total;
            end += 1;
        }
        // With no pending supply the cutoff cannot reduce this shortage.
        if pool.queue.is_empty() && pool.beyond_horizon.is_empty() {
            self.check_split(&plan.rows, &sources, ReorderTarget::Good(quantity))?;
        }
        let cutoff = self.earliest(TriggerType::MrpShortage, schedule_day, quantity, &sources)?;
        let running = pool.running_cutoff.map_or(cutoff, |date| date.max(cutoff));
        pool.running_cutoff = Some(running);
        #[cfg(feature = "test-util")]
        if let Some(dates) = &mut plan.cutoffs {
            dates.extend(
                needs[..end]
                    .iter()
                    .map(|row| (row.id, running.max(row.need_date))),
            );
        }
        let members = rows.start..rows.start + end;
        let target =
            self.consume_group(plan, pool, members.clone(), SupplyPass::Through(running))?;
        if target.is_zero() {
            return Ok(());
        }

        let first_lot = plan.rows.next_order;
        let result = &mut plan.result;
        let before = result.planned_orders.len();
        let day = result.requirements[rows.start].need_date;
        self.plan_lots(
            Trigger {
                node: &result.requirements[rows.start].node,
                trigger_type: TriggerType::MrpShortage,
                day,
                last_need: result.requirements[members.end - 1].need_date,
                target: ReorderTarget::Good(target),
                cutoff: Some(cutoff),
                floor,
                // POQ must not look past a boundary that ended this group.
                following: if day < plan.snapshot_date {
                    &[]
                } else {
                    &result.requirements[members.end..rows.end]
                },
                last_choice,
                counted: BTreeSet::new(),
            },
            pool,
            &mut plan.rows,
            &mut result.planned_orders,
            &mut plan.places,
        )?;
        for order in &result.planned_orders[before..] {
            pool.running_cutoff = pool.running_cutoff.max(Some(order.available_date));
        }
        if !self
            .consume_group(plan, pool, members, SupplyPass::NewLots(first_lot))?
            .is_zero()
        {
            return Err(error::internal_invariant(
                "the new lots must cover the group",
            ));
        }
        Ok(())
    }

    fn consume_group(
        &self,
        plan: &mut PlanState<'_>,
        pool: &mut PoolState<'_>,
        members: Range<usize>,
        pass: SupplyPass<'_>,
    ) -> Result<Decimal, PlanError> {
        let mut target = Decimal::ZERO;
        let first = plan.result.requirements[members.start].need_date;
        let refills_before = first.max(plan.snapshot_date);
        // Keep the first unconsumed lot between members. Older receipts stay in place.
        let mut cursor = 0;
        for requirement in &plan.result.requirements[members] {
            let mut need = Need {
                requirement,
                refills_before,
                open: pool.open_qty[&requirement.id],
                pegs: &mut plan.result.peggings,
                retained_orders: &mut plan.retained_orders,
            };
            if let SupplyPass::Through(day) = pass {
                let through = day.max(requirement.need_date);
                need.consume(pool, SupplyPass::Through(through))?;
                let distant = if self.snapshot.capacity.is_some() {
                    through
                } else {
                    day
                };
                if !need.open.is_zero() && distant > plan.calc_horizon_date {
                    need.consume(pool, SupplyPass::Beyond(distant))?;
                }
            } else {
                need.consume_from(pool, pass, &mut cursor)?;
            }
            pool.open_qty.insert(requirement.id, need.open);
            target = qty::checked_add(target, need.open)?;
        }
        pool.remove_spent_lots(cursor);
        Ok(target)
    }
}

// An empty list marks an unconditional check on the snapshot or a need date.
fn refill_due(pool: &PoolState<'_>, lots: &[SupplyRef]) -> bool {
    lots.is_empty()
        || lots
            .iter()
            .any(|key| pool.supplies[key].remaining_qty > Decimal::ZERO)
}

#[derive(Clone, Copy)]
enum SupplyPass<'a> {
    Beyond(NaiveDate),
    Through(NaiveDate),
    Free(Option<&'a Routes<'a>>),
    NewLots(PlannedOrderId),
}

/// The unassigned part of a single requirement, separate from its coverage fields.
struct Need<'a> {
    requirement: &'a Requirement,
    // A safety stock refill of this day or later serves only later needs.
    refills_before: NaiveDate,
    open: Decimal,
    pegs: &'a mut Vec<Pegging>,
    retained_orders: &'a mut BTreeSet<EnabledSupply>,
}

impl Need<'_> {
    fn consume(
        &mut self,
        pool: &mut PoolState<'_>,
        pass: SupplyPass<'_>,
    ) -> Result<Option<NaiveDate>, PlanError> {
        let mut cursor = 0;
        let cutoff = self.consume_from(pool, pass, &mut cursor)?;
        pool.remove_spent_lots(cursor);
        Ok(cutoff)
    }

    fn consume_from(
        &mut self,
        pool: &mut PoolState<'_>,
        pass: SupplyPass<'_>,
        index: &mut usize,
    ) -> Result<Option<NaiveDate>, PlanError> {
        let queue = if matches!(pass, SupplyPass::Beyond(_)) {
            &mut pool.beyond_horizon
        } else {
            &mut pool.queue
        };
        let day = self.requirement.need_date;
        let mut attainable_day = None;
        while self.open > Decimal::ZERO {
            let Some(key) = queue.get(*index) else { break };
            let Some(balance) = pool.supplies.get_mut(key) else {
                return Err(error::internal_invariant(format!(
                    "queued supply {key:?} has no balance"
                )));
            };
            if balance.last_usable_date.is_some_and(|last| last < day) {
                // Needs are chronological. Keep the unused balance for reporting.
                queue.remove(*index);
                continue;
            }
            let supply = pool.free_parts.get(key).unwrap_or(key);
            if pool.rework.circular(self.requirement.id, supply)
                || balance.is_refill(self.refills_before)
            {
                *index += 1;
                continue;
            }
            match pass {
                SupplyPass::Through(date) | SupplyPass::Beyond(date)
                    if balance.netting_date > Some(date) =>
                {
                    break;
                }
                SupplyPass::Free(Some(routes)) if balance.netting_date > Some(day) => {
                    // Only on-time supply reduces the quantity used to set the cutoff.
                    if attainable_day.is_none() {
                        attainable_day = Some(routes.attainable_day(
                            TriggerType::MrpShortage,
                            day,
                            self.open,
                        )?);
                    }
                    if balance.netting_date > attainable_day {
                        break;
                    }
                }
                // Reach even the last lot without reopening the cutoff for older receipts.
                SupplyPass::NewLots(first) if !matches!(key, SupplyRef::Planned(id) if *id >= first) =>
                {
                    *index += 1;
                    continue;
                }
                _ => {}
            }
            self.take(key, balance)?;
            pool.rework.record(self.requirement.id, supply);
            // Explosion uses the whole lot. The first regular peg in need order
            // sets its priority, even when part of the refill stays in reserve.
            if let SupplyRef::Planned(id) = key {
                if pool.future_inputs.contains(&self.requirement.id) {
                    self.retained_orders
                        .insert(EnabledSupply::PlannedOrder(*id));
                }
                let priority = pool.requirement_priority[&self.requirement.id];
                raise_lot(&mut pool.planned_order_priority, *id, priority);
            }
            if balance.remaining_qty.is_zero() {
                // After skipping an older receipt, compact the queue once at the end.
                if *index == 0 {
                    queue.pop_front();
                } else if matches!(pass, SupplyPass::Beyond(_)) {
                    queue.remove(*index);
                } else {
                    *index += 1;
                }
            }
        }
        Ok(attainable_day)
    }

    fn take(&mut self, key: &SupplyRef, supply: &mut SupplyBalance<'_>) -> Result<(), PlanError> {
        let quantity = self.open.min(supply.remaining_qty);
        if quantity <= Decimal::ZERO || supply.uncertain {
            return Err(error::internal_invariant(format!(
                "soft match requires positive demand and usable supply {key:?}"
            )));
        }
        self.open = qty::checked_sub(self.open, quantity)?;
        supply.remaining_qty = qty::checked_sub(supply.remaining_qty, quantity)?;
        self.pegs.push(Pegging {
            requirement_id: self.requirement.id,
            pegging_type: PeggingType::Soft,
            allocation_line_id: None,
            supply: key.clone(),
            effective_avail_date: supply.expected_date(),
            supply_uncertain: false,
            pegged_qty: quantity,
            late: supply
                .expected_date()
                .is_some_and(|date| date > self.requirement.need_date),
        });
        Ok(())
    }
}

// A sold phantom makes no lot, so its components directly cover the inherited sale.
pub(super) fn sales_or_forecast(row: &Requirement) -> bool {
    matches!(
        row.demand,
        DemandRef::SalesOrderLine(_) | DemandRef::SalesOrderLineRelease(_) | DemandRef::Forecast(_)
    )
}

struct Trigger<'a> {
    node: &'a PoolNodeKey,
    trigger_type: TriggerType,
    day: NaiveDate,
    // Last need day of a group. It equals the first day for all other lots.
    last_need: NaiveDate,
    target: ReorderTarget,
    // Late receipts may have reduced the target after this cutoff was set.
    cutoff: Option<NaiveDate>,
    floor: Decimal,
    following: &'a [Requirement],
    // Group sources must remain valid through the last member's choice day.
    last_choice: Option<NaiveDate>,
    // Supplies that already reduced a refill.
    counted: BTreeSet<SupplyRef>,
}

impl Trigger<'_> {
    // Only a reorder can ask for a fixed batch instead of good units.
    fn need(&self) -> Result<Decimal, PlanError> {
        match self.target {
            ReorderTarget::Good(units) => Ok(units),
            ReorderTarget::Starts(_) => Err(error::internal_invariant(
                "a fixed reorder batch has no need in good units",
            )),
        }
    }
}

impl Replenishment<'_> {
    fn schedule_lots(
        &self,
        trigger: TriggerType,
        target: TargetDay,
        sizes: Vec<Lot>,
    ) -> Result<ScheduledLots, PlanError> {
        sizes
            .into_iter()
            .map(|size| Ok((size, self.schedule(trigger, target, size.start)?)))
            .collect()
    }

    fn production(
        &self,
        trigger: TriggerType,
        target: TargetDay,
    ) -> Result<Option<Production<'_>>, PlanError> {
        let Some((input, route)) = rated_route(self.snapshot, self.source) else {
            return Ok(None);
        };
        Ok(Some(Production {
            input,
            route,
            snapshot: self.snapshot,
            policy: self.policy,
            site: self.calendars.site(&self.source.site_location_id)?,
            day: target.schedule,
            trigger,
            need: target.need,
            buffer_days: 0,
        }))
    }

    // No other work counts here. A lot with rates takes the hours of an empty shop, so
    // its release is the latest one that is possible. Other work can only move it earlier.
    fn schedule(
        &self,
        trigger: TriggerType,
        target: TargetDay,
        start_qty: Decimal,
    ) -> Result<Schedule, PlanError> {
        if let Some(production) = self.production(trigger, target)? {
            return Ok(production.alone(start_qty)?.0);
        }
        self.calendars.lot(
            self.source,
            self.policy,
            trigger,
            target.schedule,
            start_qty,
            self.snapshot.capacity.is_some(),
        )
    }
}

impl ItemPlanningPolicy {
    /// Returns the unsplit reorder quantity at or below the reorder point.
    ///
    /// # Errors
    ///
    /// Returns an error for a missing quantity or another lot sizing rule.
    pub fn reorder_target(&self, position: Decimal) -> Result<ReorderTarget, PlanError> {
        match self.lot_sizing_rule {
            LotSizingRule::Foq => self
                .fixed_order_qty
                .map(|fixed| ReorderTarget::Starts(StartQty::new(fixed)))
                .ok_or_else(|| error::invalid_snapshot("fixed_order_qty", &self.item_id)),
            LotSizingRule::MinMax => qty::checked_sub(
                self.max_stock_qty
                    .ok_or_else(|| error::invalid_snapshot("max_stock_qty", &self.item_id))?,
                position,
            )
            .map(ReorderTarget::Good),
            _ => Err(error::invalid_snapshot("lot_sizing_rule", &self.item_id)),
        }
    }
}

impl Routes<'_> {
    /// Evaluate the common pool once, after hard matching and before soft assignment.
    pub(super) fn reorder(
        &self,
        plan: &mut PlanState<'_>,
        pool: &mut PoolState<'_>,
        requirements: Range<usize>,
        node: &PoolNodeKey,
    ) -> Result<(), PlanError> {
        let policy = self.policy;
        let Some(point) = policy.reorder_point_qty else {
            return Err(error::internal_invariant(
                "validated ROP policy must have a reorder point",
            ));
        };
        // After hard matches the queue contains only free stock and dependable
        // receipts within the calculation horizon. Future needs have no claim yet.
        let mut position = Decimal::ZERO;
        for key in &pool.queue {
            position = qty::checked_add(position, pool.supplies[key].remaining_qty)?;
        }
        if self.snapshot.capacity.is_some() {
            // Include dependable work even if its input chain was not retained
            // for ordinary netting beyond the calculation horizon.
            for balance in pool.supplies.values().filter(|b| {
                b.receipt.is_some() && !b.uncertain && b.netting_date > Some(plan.calc_horizon_date)
            }) {
                position = qty::checked_add(position, balance.remaining_qty)?;
            }
        }
        for row in &plan.result.requirements[requirements] {
            if row.need_date > plan.snapshot_date {
                break;
            }
            position = qty::checked_sub(position, pool.open_qty[&row.id])?;
        }
        if position > point {
            return Ok(());
        }
        let target = policy.reorder_target(position)?;
        self.plan_lots(
            Trigger {
                node,
                trigger_type: TriggerType::RopTrigger,
                day: plan.snapshot_date,
                last_need: plan.snapshot_date,
                target,
                cutoff: None,
                floor: Decimal::ZERO,
                following: &[],
                last_choice: None,
                counted: BTreeSet::new(),
            },
            pool,
            &mut plan.rows,
            &mut plan.result.planned_orders,
            &mut plan.places,
        )
    }

    fn refill(
        &self,
        plan: &mut PlanState<'_>,
        pool: &mut PoolState<'_>,
        node: &PoolNodeKey,
        day: NaiveDate,
        following: Range<usize>,
    ) -> Result<(), PlanError> {
        let policy = self.policy;
        // Earlier groups can wait longer than the refill. Count those receipts
        // once and leave them available for subsequent needs.
        let mut gap = policy.safety_stock_qty;
        let mut counted = BTreeSet::new();
        let mut refill_day = None;
        let mut busy_day = None;
        // A pending refill in the ordinary queue can be late even when
        // distant receipts are already available. Reduce the trial quantity
        // by those receipts first.
        let on_time = if self.snapshot.capacity.is_some() && day > plan.calc_horizon_date {
            pool.beyond_horizon
                .partition_point(|key| pool.supplies[key].netting_date <= Some(day))
        } else {
            0
        };
        for (queue, distant) in [
            (pool.beyond_horizon.range(..on_time), true),
            (pool.queue.iter(), false),
            (pool.beyond_horizon.range(on_time..), true),
        ] {
            for key in queue {
                let balance = &pool.supplies[key];
                if distant
                    && self.snapshot.capacity.is_none()
                    && balance.netting_date > pool.running_cutoff
                {
                    break;
                }
                // All lots of a group support the floor from the first day of the group.
                let in_group = balance.place.is_some_and(|place| place.first_day <= day);
                if balance.netting_date > Some(day) && !in_group {
                    if refill_day.is_none() {
                        refill_day =
                            Some(self.attainable_day(TriggerType::SafetyStockRefill, day, gap)?);
                    }
                    // A refill that waits for other work counts from the day that it could
                    // have without it.
                    let refill = balance.receipt.and_then(|row| row.refill_date);
                    let date = balance.netting_date.min(refill.or(balance.netting_date));
                    if date > refill_day.max(pool.running_cutoff) {
                        let Some(existing) = &plan.existing else {
                            break;
                        };
                        // An earlier refill can wait for other work. A new one would wait
                        // longer, so MRP orders no second refill. An order with a history
                        // has its day and does not need this check.
                        let real = balance.receipt.is_some() && balance.place.is_none();
                        if real && busy_day.is_none() {
                            busy_day = Some(self.day_beside(existing, day, gap)?);
                        }
                        // A planned lot can arrive later than a distant receipt. The
                        // lots of a later group can also come before another supply.
                        if !real || balance.netting_date > busy_day {
                            continue;
                        }
                    }
                }
                if distant {
                    pool.refill_receipt_date = pool.refill_receipt_date.max(balance.netting_date);
                }
                // POQ skips the whole prefix that already reduced the refill.
                if !distant || self.snapshot.capacity.is_some() {
                    counted.insert(key.clone());
                }
                // Skip expired stock in both the refill and the POQ lookahead.
                if balance.last_usable_date.is_some_and(|last| last < day) {
                    continue;
                }
                if balance.remaining_qty >= gap {
                    return Ok(());
                }
                gap = qty::checked_sub(gap, balance.remaining_qty)?;
            }
        }
        self.plan_lots(
            Trigger {
                node,
                trigger_type: TriggerType::SafetyStockRefill,
                day,
                last_need: day,
                target: ReorderTarget::Good(gap),
                cutoff: refill_day,
                floor: Decimal::ZERO,
                following: &plan.result.requirements[following],
                last_choice: None,
                counted,
            },
            pool,
            &mut plan.rows,
            &mut plan.result.planned_orders,
            &mut plan.places,
        )
    }
}

impl Replenishment<'_> {
    // No lot of a split waits for another one when only the first date matters, so one
    // maximum lot is enough.
    fn trial(&self, good: Decimal) -> Result<Vec<Lot>, PlanError> {
        match self.policy.lot_sizing_rule {
            LotSizingRule::L4l | LotSizingRule::Poq => self.bounds.one_lot_for(good),
            _ => self.split_target(good),
        }
    }

    // Apply the source's lot limits after choosing the good units for a cutoff or order.
    fn split_target(&self, good: Decimal) -> Result<Vec<Lot>, PlanError> {
        match self.policy.lot_sizing_rule {
            LotSizingRule::L4l | LotSizingRule::Poq => self.bounds.lots_for(good),
            LotSizingRule::Foq => {
                let Some(fixed) = self.policy.fixed_order_qty else {
                    return Err(error::internal_invariant(
                        "validated FOQ policy must have a fixed quantity",
                    ));
                };
                self.bounds.batches_for(good, StartQty::new(fixed))
            }
            LotSizingRule::MinMax => Err(error::internal_invariant(
                "min/max requires reorder-point planning",
            )),
        }
    }

    // Return the earliest retained cutoff only if a cutoff shortened the window.
    fn lots(
        &self,
        trigger: &Trigger<'_>,
        pool: &PoolState<'_>,
        chosen: Option<(&Routes<'_>, NaiveDate, NaiveDate)>,
    ) -> Result<(Vec<Lot>, Option<NaiveDate>), PlanError> {
        if trigger.trigger_type == TriggerType::RopTrigger {
            let lots = match trigger.target {
                ReorderTarget::Starts(batch) => self.bounds.batch(batch),
                ReorderTarget::Good(units) => self.bounds.lots_for(units),
            };
            return Ok((lots?, None));
        }
        let mut shortened_cutoff = None;
        let policy = self.policy;
        let target = match policy.lot_sizing_rule {
            LotSizingRule::Poq => {
                let Some(days) = policy.period_order_days else {
                    return Err(error::internal_invariant(
                        "validated POQ policy must have a period length",
                    ));
                };
                // The target already accounts for free stock and receipts
                // through the attainable date, including any pending refill.
                let mut deficit = trigger.need()?;
                let mut peak = deficit;
                let supply = pool.lookahead(self.snapshot.capacity.is_some());
                let counted = &trigger.counted;
                let mut receipts = supply
                    .clone()
                    .filter(|(key, _)| !counted.contains(key))
                    .map(|(_, balance)| balance)
                    .peekable();
                // Stock counted toward a refill is still free for demand in consume.
                let mut free = supply.map(|(_, s)| (s, s.remaining_qty)).peekable();
                let mut unmet = Decimal::ZERO;
                let mut earliest_cutoff = None;
                for row in trigger.following {
                    if (row.need_date - trigger.day).num_days() >= i64::from(days) {
                        break;
                    }
                    let (_, sources) = sources_for(self.sources, row.need_date, self.snapshot);
                    if !sources.iter().any(|s| s.id == self.source.id) {
                        break;
                    }
                    let open = pool.open_qty[&row.id];
                    if let Some((routes, available, first)) = chosen
                        && available > row.need_date
                        && open > Decimal::ZERO
                    {
                        // Earlier needs have first claim on receipts through this day.
                        unmet = qty::checked_add(unmet, open)?;
                        while let Some((receipt, left)) = free.peek_mut() {
                            if receipt.netting_date > Some(row.need_date) {
                                break;
                            }
                            if receipt
                                .last_usable_date
                                .is_none_or(|last| last >= row.need_date)
                            {
                                if *left >= unmet {
                                    *left = qty::checked_sub(*left, unmet)?;
                                    unmet = Decimal::ZERO;
                                    break;
                                }
                                unmet = qty::checked_sub(unmet, *left)?;
                            }
                            free.next();
                        }
                        if unmet > Decimal::ZERO {
                            let cutoff = routes.attainable_day(
                                TriggerType::MrpShortage,
                                row.need_date,
                                open.min(unmet),
                            )?;
                            if available > cutoff {
                                shortened_cutoff =
                                    Some(earliest_cutoff.map_or(first, |date| first.min(date)));
                                break;
                            }
                            if earliest_cutoff.is_none_or(|date| cutoff < date) {
                                earliest_cutoff = Some(cutoff);
                            }
                        }
                    }
                    // Only demand can raise the peak. Count each receipt once, before
                    // same-day demand, and carry any negative deficit forward as stock.
                    while let Some(receipt) =
                        receipts.next_if(|s| s.netting_date <= Some(row.need_date))
                    {
                        deficit = qty::checked_sub(deficit, receipt.remaining_qty)?;
                    }
                    deficit = qty::checked_add(deficit, open)?;
                    if trigger.trigger_type == TriggerType::MrpShortage && policy.combine_days > 0 {
                        // Stock can exceed the needs so far. Then nothing must start.
                        let window = qty::checked_add(deficit, trigger.floor)?.max(Decimal::ZERO);
                        if !self.bounds.fits(window)? {
                            break;
                        }
                    }
                    peak = peak.max(deficit);
                }
                // The constant floor shifts the whole window by the same amount.
                qty::checked_add(peak, trigger.floor)?
            }
            _ => trigger.need()?,
        };
        Ok((self.split_target(target)?, shortened_cutoff))
    }
}

impl Routes<'_> {
    pub(super) fn common_source(&self, first: NaiveDate, last: NaiveDate) -> bool {
        let (_, sources) = self.for_schedule(first);
        let (choice, _) = sources_for(self.sources, last, self.snapshot);
        sources.iter().any(|source| source.valid_on(choice))
    }

    pub(super) fn dated_lots(
        &self,
        plan: &mut PlanState<'_>,
        pool: &mut PoolState<'_>,
        node: &PoolNodeKey,
        window: std::ops::RangeInclusive<NaiveDate>,
        units: Decimal,
        trigger_type: TriggerType,
    ) -> Result<(), PlanError> {
        let (day, last_need) = window.into_inner();
        let (choice, _) = sources_for(self.sources, last_need, self.snapshot);
        self.plan_lots(
            Trigger {
                node,
                trigger_type,
                day,
                last_need,
                target: ReorderTarget::Good(units),
                cutoff: None,
                floor: Decimal::ZERO,
                following: &[],
                last_choice: Some(choice),
                counted: BTreeSet::new(),
            },
            pool,
            &mut plan.rows,
            &mut plan.result.planned_orders,
            &mut plan.places,
        )
    }

    pub(super) fn date_lot(
        &self,
        order: &mut PlannedOrder,
        due: NaiveDate,
    ) -> Result<(), PlanError> {
        let route = &self.by_id[&order.item_source_id];
        let day = TargetDay {
            need: due,
            schedule: due,
        };
        let start = if let Some(shop) = route.production(TriggerType::MrpShortage, day)? {
            shop.latest_release(order.start_qty, NaiveDate::MIN)?
        } else {
            None
        };
        order.mrp_start_date = Some(match start {
            Some(start) => start,
            None => route
                .calendars
                .for_quantity(route.source, order.start_qty)?
                .backward(due, self.policy.gr_processing_days)?,
        });
        order.mrp_due_date = Some(due);
        if self.snapshot.capacity.is_none() {
            let (target, _) = self.for_schedule(due);
            let schedule = self.lot_schedule(order, due)?;
            order.set_schedule(route.calendars.order_early(
                route.source,
                self.policy,
                order.trigger_type,
                target.schedule,
                order.start_qty,
                schedule,
            )?);
        }
        Ok(())
    }

    fn plan_lots(
        &self,
        trigger: Trigger<'_>,
        pool: &mut PoolState<'_>,
        rows: &mut PlanRows,
        orders: &mut Vec<PlannedOrder>,
        places: &mut Vec<Place>,
    ) -> Result<(), PlanError> {
        // A fence can move the release past expiry without changing the source.
        let (source, lots) = self.on(&trigger, pool, rows)?;
        // The selected trial already sized the split. Reserve its exact count
        // once, before creating orders and supplies.
        rows.reserve(lots.len())?;
        let route = &self.by_id[&source.id];
        let intercompany = route.intercompany;
        let (day, _) = self.for_schedule(trigger.day);
        let order_type = match source.source_type {
            SourceType::Buy => OrderType::Purchase,
            SourceType::Make => OrderType::Work,
            SourceType::Transfer => OrderType::Transfer,
        };
        for (split_index, (size, mut schedule)) in (1..).zip(lots) {
            // With capacity, the hours by date move the purchase after all items are netted.
            if self.snapshot.capacity.is_none() {
                schedule = route.calendars.order_early(
                    source,
                    self.policy,
                    trigger.trigger_type,
                    day.schedule,
                    size.start,
                    schedule,
                )?;
            }
            let id = rows.next_order;
            rows.next_order.0 += 1;
            let order = PlannedOrder {
                id,
                node: trigger.node.clone(),
                item_source_id: source.id.clone(),
                order_type,
                intercompany,
                vendor_id: source.vendor_id.clone(),
                src_site_location_id: source.src_site_location_id.clone(),
                bom_id: source.bom_id.clone(),
                bom_revision_id: source.bom_revision_id.clone(),
                split_index,
                quantity: size.good,
                start_qty: size.start,
                mrp_start_date: None,
                mrp_due_date: None,
                required_release_date: schedule.required_release_date,
                release_date: schedule.release_date,
                receipt_date: schedule.receipt_date,
                available_date: schedule.available_date,
                projected_available_date: None,
                past_due: schedule.past_due,
                trigger_type: trigger.trigger_type,
            };
            orders.push(order);
            let first_day = trigger.day.max(self.snapshot.snapshot_date);
            let place = Place {
                first_day,
                last_need: trigger.last_need.max(first_day),
                trigger_type: trigger.trigger_type,
                number: pool.next_number(first_day, trigger.trigger_type),
                plan_date: if self.snapshot.capacity.is_some() {
                    first_day
                } else {
                    schedule.available_date
                },
            };
            places.push(place);
            let key = SupplyRef::Planned(id);
            let balance = SupplyBalance {
                durable_key: "",
                receipt: None,
                remaining_qty: size.good,
                // With capacity, a lot covers its needs from the first one on. The
                // real dates follow after all items are netted.
                netting_date: Some(if self.snapshot.capacity.is_some() {
                    trigger.day
                } else {
                    schedule.available_date
                }),
                later_date: None,
                last_usable_date: None,
                uncertain: false,
                place: self.snapshot.capacity.is_some().then_some(place),
                ahead: false,
                early: false,
            };
            pool.add_lot(key, balance)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::NaiveDate;
    use rust_decimal::Decimal;

    use super::{PlanState, PoolState, SupplyBalance, replenishment, run};
    use crate::{
        ActionTarget, ActionType, ExtKey, LotSizingRule, OrderType, Pegging, PeggingType,
        PlanError, PlannedOrderId, PlanningMethod, PlanningResult, PlanningSnapshot, PoolNodeKey,
        ReqId, SupplyRef, TriggerType,
        fixture::{SnapshotBuilder, day},
        graph,
        net::tests::net,
        schedule::CalendarIndex,
        validate,
    };

    #[test]
    fn empty_schedule_reports_an_internal_invariant() {
        let error = super::latest_available(&[]).expect_err("empty lots must fail");
        assert!(error.is_internal_invariant());
    }

    fn buy(lead: u32) -> (SnapshotBuilder, PoolNodeKey) {
        let mut b = SnapshotBuilder::default();
        let item = b.item("part");
        b.buy(&item, lead);
        (b, item)
    }

    // Keep the pool for assertions on unassigned supply and demand after netting.
    fn single_pool(
        snapshot: &PlanningSnapshot,
    ) -> Result<(PoolState<'_>, PlanningResult), PlanError> {
        validate(snapshot)?;
        let calendars = CalendarIndex::new(snapshot)?;
        let graph = graph::build(snapshot)?;
        let mut plan = PlanState::new(snapshot, &graph, &calendars)?;
        let Some((pool_id, mut pool)) = plan.pending.values_mut().find_map(BTreeMap::pop_first)
        else {
            unreachable!("fixture needs one pool");
        };
        let sources: Vec<_> = snapshot.sources.iter().collect();
        let routes = replenishment(
            snapshot,
            &graph.order[0],
            &snapshot.policies[0],
            &sources,
            &calendars,
            &BTreeMap::new(),
        )?;
        let requirements = plan.prepare_pool(&mut pool, &snapshot.policies[0], &pool_id)?;
        run(&mut plan, &mut pool, requirements, routes.as_ref(), None)?;
        Ok((pool, plan.result))
    }

    fn assert_soft(
        peg: &Pegging,
        id: ReqId,
        supply: &SupplyRef,
        quantity: i32,
        date: Option<NaiveDate>,
        late: bool,
    ) {
        assert_eq!(peg.requirement_id, id);
        assert_eq!(peg.pegging_type, PeggingType::Soft);
        assert_eq!(peg.allocation_line_id, None);
        assert_eq!(&peg.supply, supply);
        assert_eq!(peg.pegged_qty, Decimal::from(quantity));
        assert_eq!(peg.effective_avail_date, date);
        assert_eq!(peg.late, late);
        assert!(!peg.supply_uncertain);
    }

    #[test]
    fn two_requirements_share_one_late_receipt() -> Result<(), PlanError> {
        let (mut b, item) = buy(5);
        b.sale(&item, 4, 1);
        b.sale(&item, 6, 2);
        let po = b.po(&item, 10, 4);
        let snapshot = b.build();
        let (pool, result) = single_pool(&snapshot)?;

        assert_eq!(result.peggings.len(), 2);
        assert_soft(&result.peggings[0], ReqId(1), &po, 4, Some(day(4)), true);
        assert_soft(&result.peggings[1], ReqId(2), &po, 6, Some(day(4)), true);
        assert_eq!(pool.supplies[&po].remaining_qty, Decimal::ZERO);
        assert!(result.planned_orders.is_empty());
        Ok(())
    }

    #[test]
    fn row_01_late_po_beats_a_new_purchase() -> Result<(), PlanError> {
        let (mut b, item) = buy(5);
        b.sale(&item, 10, 2);
        let po = b.po(&item, 10, 4);
        let result = net(&b.build())?;
        assert_eq!(result.peggings.len(), 1);
        assert_soft(&result.peggings[0], ReqId(1), &po, 10, Some(day(4)), true);
        assert!(result.planned_orders.is_empty());
        Ok(())
    }

    #[test]
    fn row_02_buy_only_the_shortfall_after_the_earlier_po() -> Result<(), PlanError> {
        let (mut b, item) = buy(5);
        b.sale(&item, 10, 2);
        let first = b.po(&item, 4, 4);
        let later = b.po(&item, 6, 30);
        let snapshot = b.build();
        let (pool, result) = single_pool(&snapshot)?;
        assert_eq!(result.planned_orders.len(), 1);
        let order = &result.planned_orders[0];
        assert_eq!(order.quantity, Decimal::from(6));
        assert_eq!(order.available_date, day(5));
        assert_eq!(result.peggings.len(), 2);
        assert_soft(&result.peggings[0], ReqId(1), &first, 4, Some(day(4)), true);
        assert_soft(
            &result.peggings[1],
            ReqId(1),
            &SupplyRef::Planned(order.id),
            6,
            Some(day(5)),
            true,
        );
        assert_eq!(pool.supplies[&later].remaining_qty, Decimal::from(6));
        assert_eq!(pool.queue, [later]);
        Ok(())
    }

    #[test]
    fn row_03_minimum_lot_covers_both_needs_at_the_attainable_day() -> Result<(), PlanError> {
        let (mut b, item) = buy(5);
        b.sale(&item, 4, 1);
        b.sale(&item, 6, 2);
        let mut snapshot = b.build();
        snapshot.sources[0].min_order_qty = Decimal::TEN;
        let (pool, result) = single_pool(&snapshot)?;
        assert_eq!(result.planned_orders.len(), 1);
        let order = &result.planned_orders[0];
        assert_eq!(order.quantity, Decimal::TEN);
        assert_eq!(order.available_date, day(5));
        let lot = SupplyRef::Planned(order.id);
        assert_eq!(result.peggings.len(), 2);
        assert_soft(&result.peggings[0], ReqId(1), &lot, 4, Some(day(5)), true);
        assert_soft(&result.peggings[1], ReqId(2), &lot, 6, Some(day(5)), true);
        assert_eq!(pool.supplies[&lot].remaining_qty, Decimal::ZERO);
        assert!(pool.queue.is_empty());
        Ok(())
    }

    #[test]
    fn row_04_on_time_planned_order_leaves_distant_po_unassigned() -> Result<(), PlanError> {
        let (mut b, item) = buy(2);
        b.sale(&item, 10, 2);
        let po = b.po(&item, 10, 30);
        let snapshot = b.build();
        let (pool, result) = single_pool(&snapshot)?;
        assert_eq!(result.planned_orders.len(), 1);
        let order = &result.planned_orders[0];
        assert_eq!(order.quantity, Decimal::TEN);
        assert_eq!(order.available_date, day(2));
        assert_eq!(order.required_release_date, day(0));
        assert!(!order.past_due);
        assert_eq!(result.peggings.len(), 1);
        assert_soft(
            &result.peggings[0],
            ReqId(1),
            &SupplyRef::Planned(order.id),
            10,
            Some(day(2)),
            false,
        );
        assert_eq!(pool.supplies[&po].remaining_qty, Decimal::TEN);
        assert_eq!(pool.queue, [po]);
        Ok(())
    }

    #[test]
    fn row_08_free_stock_completes_a_blocked_allocation_without_buying() -> Result<(), PlanError> {
        let (mut b, item) = buy(2);
        let sale = b.sale(&item, 10, 2);
        let free = b.free_stock(&item, 4);
        let blocked = b.blocked_inventory(&item, 6);
        b.hard_allocation(&blocked, &sale, 6);
        let result = net(&b.build())?;
        assert_eq!(result.peggings.len(), 2);
        let hard = &result.peggings[0];
        assert_eq!(hard.pegging_type, PeggingType::Hard);
        assert_eq!(hard.supply, blocked);
        assert!(hard.supply_uncertain);
        assert_eq!(hard.pegged_qty, Decimal::from(6));
        assert_soft(&result.peggings[1], ReqId(1), &free, 4, None, false);
        assert!(result.planned_orders.is_empty());
        assert_eq!(result.actions.len(), 1);
        assert_eq!(result.actions[0].action_type, ActionType::BlockedAllocation);
        assert_eq!(
            result.actions[0].target,
            ActionTarget::Requirement(ReqId(1))
        );
        Ok(())
    }

    #[test]
    fn unreserved_undated_po_cannot_cover_the_shortfall() -> Result<(), PlanError> {
        let (mut b, item) = buy(2);
        b.sale(&item, 10, 2);
        let free = b.free_stock(&item, 4);
        let undated = b.undated_po(&item, 6);
        let snapshot = b.build();
        let (pool, result) = single_pool(&snapshot)?;
        assert_eq!(pool.uncertain, [undated]);
        assert!(pool.queue.is_empty());
        assert_eq!(result.planned_orders.len(), 1);
        let order = &result.planned_orders[0];
        assert_eq!(order.quantity, Decimal::from(6));
        assert_eq!(result.peggings.len(), 2);
        assert_soft(&result.peggings[0], ReqId(1), &free, 4, None, false);
        assert_soft(
            &result.peggings[1],
            ReqId(1),
            &SupplyRef::Planned(order.id),
            6,
            Some(day(2)),
            false,
        );
        Ok(())
    }

    #[test]
    fn surplus_precedes_a_distant_po_and_reduces_the_next_purchase() -> Result<(), PlanError> {
        let (mut b, item) = buy(2);
        b.sale(&item, 4, 2);
        b.sale(&item, 17, 6);
        let later = b.po(&item, 17, 9);
        let mut snapshot = b.build();
        snapshot.sources[0].min_order_qty = Decimal::TEN;
        let (pool, result) = single_pool(&snapshot)?;
        assert_eq!(result.planned_orders.len(), 2);
        let first = &result.planned_orders[0];
        let next = &result.planned_orders[1];
        assert_eq!(first.quantity, Decimal::TEN);
        assert_eq!(next.quantity, Decimal::from(11));
        assert_eq!(next.split_index, 1);
        assert_eq!(next.release_date, day(4));
        assert_eq!(result.peggings.len(), 3);
        assert_soft(
            &result.peggings[1],
            ReqId(2),
            &SupplyRef::Planned(first.id),
            6,
            Some(day(2)),
            false,
        );
        assert_soft(
            &result.peggings[2],
            ReqId(2),
            &SupplyRef::Planned(next.id),
            11,
            Some(day(6)),
            false,
        );
        assert_eq!(pool.queue, [later]);
        Ok(())
    }

    #[test]
    fn split_lots_share_dates_and_leave_surplus_only_on_the_last_lot() -> Result<(), PlanError> {
        let (mut b, item) = buy(3);
        b.sale(&item, 21, 2);
        let mut snapshot = b.build();
        snapshot.policies[0].gr_processing_days = 1;
        let source = &mut snapshot.sources[0];
        source.min_order_qty = Decimal::from(3);
        source.max_order_qty = Some(Decimal::TEN);
        source.order_multiple = Some(Decimal::TWO);
        let (pool, result) = single_pool(&snapshot)?;
        assert_eq!(result.planned_orders.len(), 3);
        assert_eq!(result.peggings.len(), 3);
        // 22 ordered, with a minimum of 4 per lot. Day 2 minus 1 GR and 3 lead days is Day -2.
        for (i, (id, ordered, used)) in [(1, 10, 10), (2, 8, 8), (3, 4, 3)].into_iter().enumerate()
        {
            let order = &result.planned_orders[i];
            assert_eq!(order.id, PlannedOrderId(id));
            assert_eq!(u64::from(order.split_index), id);
            assert_eq!(order.quantity, Decimal::from(ordered));
            assert_eq!(order.node, item);
            assert_eq!(order.order_type, OrderType::Purchase);
            assert_eq!(order.item_source_id, snapshot.sources[0].id);
            assert_eq!(order.vendor_id, snapshot.sources[0].vendor_id);
            assert!(!order.intercompany);
            assert_eq!(order.trigger_type, TriggerType::MrpShortage);
            assert_eq!(order.required_release_date, day(-2));
            assert!(order.past_due);
            assert_eq!(order.release_date, day(0));
            assert_eq!(order.receipt_date, day(3));
            assert_eq!(order.available_date, day(4));
            assert_eq!(order.projected_available_date, None);
            assert_soft(
                &result.peggings[i],
                ReqId(1),
                &SupplyRef::Planned(order.id),
                used,
                Some(day(4)),
                true,
            );
        }
        let last = SupplyRef::Planned(PlannedOrderId(3));
        assert_eq!(pool.supplies[&last].remaining_qty, Decimal::ONE);
        assert_eq!(pool.queue, [last]);
        Ok(())
    }

    #[test]
    fn none_and_rop_wait_for_all_later_receipts_and_leave_the_rest_open() -> Result<(), PlanError> {
        for method in [PlanningMethod::None, PlanningMethod::Rop] {
            let (mut b, item) = buy(1);
            b.sale(&item, 9, 2);
            b.sale(&item, 3, 3);
            let earlier = b.po(&item, 2, 30);
            let later = b.po(&item, 4, 90);
            let mut snapshot = b.build();
            let policy = &mut snapshot.policies[0];
            policy.planning_method = method;
            if method == PlanningMethod::None {
                snapshot.sources.clear();
            } else {
                policy.lot_sizing_rule = LotSizingRule::Foq;
                policy.fixed_order_qty = Some(Decimal::TEN);
                policy.reorder_point_qty = Some(Decimal::ONE);
            }
            let (pool, result) = single_pool(&snapshot)?;
            assert_eq!(result.peggings.len(), 2);
            assert_soft(
                &result.peggings[0],
                ReqId(1),
                &earlier,
                2,
                Some(day(30)),
                true,
            );
            assert_soft(
                &result.peggings[1],
                ReqId(1),
                &later,
                4,
                Some(day(90)),
                true,
            );
            assert_eq!(pool.open_qty[&ReqId(1)], Decimal::from(3));
            assert_eq!(pool.open_qty[&ReqId(2)], Decimal::from(3));
            assert!(result.planned_orders.is_empty());
        }
        Ok(())
    }

    #[test]
    fn shuffled_ties_and_late_receipts_preserve_pegs_and_orders() -> Result<(), PlanError> {
        let (mut b, item) = buy(5);
        b.sale(&item, 8, 2);
        b.sale(&item, 3, 2);
        let first = b.po(&item, 1, 2);
        let second = b.po(&item, 2, 2);
        let late = b.po(&item, 1, 4);
        let equal = b.po(&item, 2, 5);
        b.po(&item, 10, 6);
        let mut snapshot = b.build();
        let result = net(&snapshot)?;
        snapshot.demands.reverse();
        snapshot.supplies.rotate_left(2);
        snapshot.supplies.reverse();
        assert_eq!(net(&snapshot)?, result);
        assert_eq!(result.peggings.len(), 6);
        assert_soft(
            &result.peggings[0],
            ReqId(1),
            &first,
            1,
            Some(day(2)),
            false,
        );
        assert_soft(
            &result.peggings[1],
            ReqId(1),
            &second,
            2,
            Some(day(2)),
            false,
        );
        assert_soft(&result.peggings[2], ReqId(1), &late, 1, Some(day(4)), true);
        assert_soft(&result.peggings[3], ReqId(1), &equal, 2, Some(day(5)), true);
        assert_eq!(result.planned_orders.len(), 1);
        assert_eq!(result.planned_orders[0].quantity, 5.into());
        assert_soft(
            &result.peggings[4],
            ReqId(1),
            &SupplyRef::Planned(PlannedOrderId(1)),
            2,
            Some(day(5)),
            true,
        );
        assert_soft(
            &result.peggings[5],
            ReqId(2),
            &SupplyRef::Planned(PlannedOrderId(1)),
            3,
            Some(day(5)),
            true,
        );
        Ok(())
    }

    #[test]
    fn equal_day_surplus_sorts_by_supply_key_even_when_inserted_in_reverse() -> Result<(), PlanError>
    {
        let (mut b, item) = buy(2);
        let po = b.po(&item, 1, 3);
        let snapshot = b.build();
        let (mut pool, _) = single_pool(&snapshot)?;
        let first = SupplyRef::Planned(PlannedOrderId(1));
        let second = SupplyRef::Planned(PlannedOrderId(2));
        for key in [&second, &first] {
            pool.add_lot(
                key.clone(),
                SupplyBalance {
                    durable_key: Default::default(),
                    receipt: None,
                    remaining_qty: Decimal::ONE,
                    netting_date: Some(day(3)),
                    later_date: None,
                    last_usable_date: None,
                    uncertain: false,
                    place: None,
                    ahead: false,
                    early: false,
                },
            )?;
        }
        assert_eq!(pool.queue, [po, first, second]);
        Ok(())
    }

    #[test]
    fn pools_share_planned_order_ids_but_only_unreserved_supply_can_be_reused()
    -> Result<(), PlanError> {
        let (mut b, item) = buy(2);
        let project = PoolNodeKey {
            demand_pool_id: ExtKey("project".into()),
            ..item.clone()
        };
        b.sale(&project, 2, 1);
        let reserved = b.sale(&item, 4, 5);
        b.sale(&item, 3, 2);
        let po = b.po(&item, 5, 2);
        b.hard_allocation(&po, &reserved, 4);
        let result = net(&b.build())?;
        assert_eq!(result.planned_orders.len(), 2);
        let common = &result.planned_orders[0];
        let isolated = &result.planned_orders[1];
        assert_eq!(common.node, item);
        assert_eq!(common.id, PlannedOrderId(1));
        assert_eq!(common.quantity, Decimal::TWO);
        assert_eq!(isolated.node, project);
        assert_eq!(isolated.id, PlannedOrderId(2));
        assert_eq!(isolated.quantity, Decimal::TWO);
        assert_eq!(result.peggings.len(), 4);
        assert_eq!(result.peggings[0].pegging_type, PeggingType::Hard);
        assert_eq!(result.peggings[0].requirement_id, ReqId(2));
        assert_soft(&result.peggings[1], ReqId(1), &po, 1, Some(day(2)), false);
        assert_soft(
            &result.peggings[2],
            ReqId(1),
            &SupplyRef::Planned(common.id),
            2,
            Some(day(2)),
            false,
        );
        assert_soft(
            &result.peggings[3],
            ReqId(3),
            &SupplyRef::Planned(isolated.id),
            2,
            Some(day(2)),
            true,
        );
        Ok(())
    }

    #[test]
    fn planned_work_order_uses_the_effective_source_and_selected_revision() -> Result<(), PlanError>
    {
        let mut b = SnapshotBuilder::default();
        let item = b.item("assembly");
        let revision = b.bom(&item);
        let make = b.make(&item, &revision, 3);
        b.buy(&item, 1);
        b.buy(&item, 2);
        b.sale(&item, 5, 8);
        let mut snapshot = b.build();
        snapshot.sources[1].active = false;
        snapshot.sources[2].expiration_date = Some(day(-1));
        let result = net(&snapshot)?;
        assert_eq!(result.planned_orders.len(), 1);
        let order = &result.planned_orders[0];
        assert_eq!(order.item_source_id, make);
        assert_eq!(order.order_type, OrderType::Work);
        assert_eq!(order.bom_id, snapshot.sources[0].bom_id);
        assert_eq!(order.bom_revision_id, Some(revision));
        assert_eq!(order.release_date, day(5));
        assert_eq!(order.available_date, day(8));
        Ok(())
    }

    #[test]
    fn consolidated_transfers_compare_site_ownership() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("part");
        let origin = b.site(&ExtKey("daily".into()));
        let upstream = b.item_at("part", &origin);
        b.buy(&upstream, 1);
        b.transfer(&item, &origin, 2);
        b.sale(&item, 5, 8);
        let mut snapshot = b.build();
        snapshot.scope_subsidiary_id = None;
        let local = net(&snapshot)?;
        assert!(!local.planned_orders[0].intercompany);
        snapshot.sites[1].subsidiary_id = ExtKey("other".into());
        let cross = net(&snapshot)?;
        let transfer = &cross.planned_orders[0];
        assert_eq!(transfer.order_type, OrderType::Transfer);
        assert_eq!(transfer.src_site_location_id.as_ref(), Some(&origin));
        assert!(transfer.intercompany);
        assert_eq!(transfer.release_date, day(6));
        assert_eq!(transfer.receipt_date, day(8));
        Ok(())
    }
}

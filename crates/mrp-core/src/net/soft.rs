//! Size and schedule lots for a shortage or a reorder.

use std::collections::BTreeMap;
use std::ops::Range;

use chrono::NaiveDate;
use rust_decimal::Decimal;

use super::{
    PlanRows, PlanState,
    material::Peak,
    places::Place,
    state::{PoolState, SupplyBalance},
};
use crate::{
    DemandRef, ExtKey, ItemPlanningPolicy, ItemSource, LotSizingRule, NodeKey, OrderType,
    PlanError, PlannedOrder, PlanningSnapshot, PoolNodeKey, Requirement, SourceType, SupplyRef,
    TriggerType,
    capacity::{Production, rated_route},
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
type Trial<'a> = (&'a ItemSource, ScheduledLots);

// A rejected trial spends no lots. Keep its error in case no source fits.
fn candidate(
    sizes: Result<Vec<Lot>, PlanError>,
    rejected: &mut Option<PlanError>,
) -> Result<Option<Vec<Lot>>, PlanError> {
    match sizes {
        Err(e) if e.is_lot_limit_exceeded() => {
            rejected.get_or_insert(e);
            Ok(None)
        }
        result => result.map(Some),
    }
}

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
        rows: &PlanRows,
    ) -> Result<(&ItemSource, ScheduledLots), PlanError> {
        #[cfg(test)]
        SOURCE_CHOICES.with(|count| count.set(count.get() + 1));
        let (day, mut sources) = self.for_schedule(trigger.day);
        if let Some(last) = trigger.last_choice {
            sources.retain(|source| source.valid_on(last));
        }
        if trigger.period.len() > 1 && trigger.last_choice.is_none() {
            return self.period_lots(trigger, rows, day, &sources);
        }
        self.check_split(rows, &sources, trigger.target)?;
        let schedule = |route: &Replenishment<'_>, sizes| {
            route.schedule_lots(trigger.trigger_type, day, sizes)
        };
        let mut rejected = None;
        let mut candidates = Vec::with_capacity(sources.len());
        for &source in &sources {
            let route = &self.by_id[&source.id];
            let sizes = match trigger.target {
                ReorderTarget::Starts(batch) => route.bounds.batch(batch),
                ReorderTarget::Good(units) if trigger.trigger_type == TriggerType::RopTrigger => {
                    route.bounds.lots_for(units)
                }
                ReorderTarget::Good(units) => route.split_target(units, trigger.period.len()),
            };
            let Some(sizes) = candidate(sizes, &mut rejected)? else {
                continue;
            };
            let lots = schedule(route, sizes)?;
            let available = latest_available(&lots)?;
            candidates.push((source, (lots, available, source.source_type)));
        }
        let (source, (lots, _, _)) = choose(candidates, |(lots, available, ty)| {
            Some(self.timing(trigger, lots, *available, *ty))
        })
        .ok_or_else(|| {
            rejected.unwrap_or_else(|| {
                error::missing_route(self.node.clone(), day.schedule, Box::new([]))
            })
        })?;
        Ok((source, lots))
    }

    // Each source competes with the part of the period it can supply.
    // A late winner can lose later days to a faster route. Resizing can
    // change the number of splits, so check the first deadline again.
    fn period_lots<'a>(
        &'a self,
        trigger: &Trigger<'_>,
        rows: &PlanRows,
        day: TargetDay,
        sources: &[&'a ItemSource],
    ) -> Result<(&'a ItemSource, ScheduledLots), PlanError> {
        let peaks = trigger.period;
        // A discarded trial can exceed the remaining rows. Only the first
        // need is common to every trial. Reserve the winner in plan_lots.
        self.check_split(rows, sources, ReorderTarget::Good(peaks[0].units))?;
        let kind = trigger.trigger_type;
        let mut rejected = None;
        let mut candidates = Vec::new();
        for &source in sources {
            let count = peaks
                .iter()
                .take_while(|peak| {
                    source.valid_on(sources_for(self.sources, peak.date, self.snapshot).0)
                })
                .count();
            let target = peaks[count - 1].units;
            let route = &self.by_id[&source.id];
            let Some(sizes) = candidate(route.split_target(target, count), &mut rejected)? else {
                continue;
            };
            let lots = route.schedule_lots(kind, day, sizes)?;
            let available = latest_available(&lots)?;
            candidates.push((source, (lots, available, source.source_type, count)));
        }
        let (source, (mut lots, available, _, count)) =
            choose(candidates, |(lots, available, ty, _)| {
                Some(self.timing(trigger, lots, *available, *ty))
            })
            .ok_or_else(|| {
                rejected.unwrap_or_else(|| {
                    error::missing_route(self.node.clone(), day.schedule, Box::new([]))
                })
            })?;
        if available <= trigger.day {
            return Ok((source, lots));
        }
        let first = self.attainable_day(kind, trigger.day, peaks[0].units)?;
        let mut cutoff = first;
        for i in 1..count {
            let Peak {
                date, units: total, ..
            } = peaks[i];
            if date >= available {
                break;
            }
            let deadline =
                self.attainable_day(kind, date, qty::checked_sub(total, peaks[i - 1].units)?)?;
            if available > deadline {
                let route = &self.by_id[&source.id];
                lots =
                    route.schedule_lots(kind, day, route.split_target(peaks[i - 1].units, i)?)?;
                if latest_available(&lots)? > cutoff {
                    lots =
                        route.schedule_lots(kind, day, route.split_target(peaks[0].units, 1)?)?;
                }
                break;
            }
            cutoff = cutoff.min(deadline);
        }
        if latest_available(&lots)? > first {
            return self.on(
                &Trigger {
                    period: &[],
                    target: ReorderTarget::Good(peaks[0].units),
                    ..*trigger
                },
                rows,
            );
        }
        Ok((source, lots))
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

    /// Returns the grouping window in days. Zero keeps days separate.
    pub(super) fn group_days(&self) -> i64 {
        let days = self.policy.combine_days;
        i64::from(if self.policy.combines_needs() {
            days
        } else {
            0
        })
    }

    pub(super) fn source(&self, id: &ExtKey) -> &ItemSource {
        self.by_id[id].source
    }
}

/// The selected route and legal lot sizes for one source.
#[derive(Debug)]
struct Replenishment<'a> {
    source: &'a ItemSource,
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
    target: ReorderTarget,
    // Group sources must remain valid through the last member's choice day.
    last_choice: Option<NaiveDate>,
    period: &'a [Peak],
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
            source: self.source,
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
        // receipts. Future needs have no claim yet.
        let mut position = Decimal::ZERO;
        for key in &pool.queue {
            position = qty::checked_add(position, pool.supplies[key].remaining_qty)?;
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
                target,
                last_choice: None,
                period: &[],
            },
            None,
            pool,
            &mut plan.rows,
            &mut plan.result.planned_orders,
            &mut plan.places,
        )
    }
}

impl Replenishment<'_> {
    // The largest actual lot sets the date when no lot waits for another.
    fn trial(&self, good: Decimal) -> Result<Vec<Lot>, PlanError> {
        match self.policy.lot_sizing_rule {
            LotSizingRule::L4l | LotSizingRule::Poq => self.bounds.one_lot_for(good),
            _ => self.split_target(good, 1),
        }
    }

    // Apply the source's lot limits after choosing the good units for a cutoff or order.
    fn split_target(&self, good: Decimal, days: usize) -> Result<Vec<Lot>, PlanError> {
        match self.policy.lot_sizing_rule {
            LotSizingRule::L4l | LotSizingRule::Poq => self.bounds.for_days(days).lots_for(good),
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
}

impl<'a> Routes<'a> {
    /// Check later days against the source for the first shortage alone.
    /// POQ keeps all sources that can supply the first day.
    pub(super) fn group_window<'b>(
        &'b self,
        node: &PoolNodeKey,
        first: Peak,
        trigger_type: TriggerType,
        rows: &PlanRows,
    ) -> Result<(impl Fn(NaiveDate) -> bool + use<'a, 'b>, Option<Trial<'b>>), PlanError> {
        let (_, mut sources) = self.for_schedule(first.date);
        let trial = if sources.len() > 1 && self.policy.lot_sizing_rule != LotSizingRule::Poq {
            let (source, lots) = self.on(
                &Trigger {
                    node,
                    trigger_type,
                    day: first.date,
                    target: ReorderTarget::Good(first.units),
                    last_choice: None,
                    period: &[first],
                },
                rows,
            )?;
            sources.clear();
            sources.push(source);
            Some((source, lots))
        } else {
            None
        };
        Ok((
            move |last| {
                let (choice, _) = sources_for(self.sources, last, self.snapshot);
                sources.iter().any(|source| source.valid_on(choice))
            },
            trial,
        ))
    }

    pub(super) fn group_lots(
        &self,
        plan: &mut PlanState<'_>,
        pool: &mut PoolState<'_>,
        node: &PoolNodeKey,
        peaks: &[Peak],
        trigger_type: TriggerType,
        mut first: Option<Trial<'_>>,
    ) -> Result<(), PlanError> {
        let day = peaks[0].date;
        let poq = self.policy.lot_sizing_rule == LotSizingRule::Poq;
        let mut place = |group: &[Peak]| {
            let last = group[group.len() - 1];
            let (choice, _) = sources_for(self.sources, last.date, self.snapshot);
            self.plan_lots(
                Trigger {
                    node,
                    trigger_type,
                    day,
                    target: ReorderTarget::Good(last.units),
                    last_choice: (!poq).then_some(choice),
                    period: group,
                },
                if group.len() == 1 { first.take() } else { None },
                pool,
                &mut plan.rows,
                &mut plan.result.planned_orders,
                &mut plan.places,
            )
        };
        // A group can span several due dates. If the trial is too large,
        // size the first day alone and leave later days to the daily balance.
        match place(peaks) {
            Err(e) if peaks.len() > 1 && e.is_lot_limit_exceeded() => place(&peaks[..1]),
            result => result,
        }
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
        if self.snapshot.capacity.is_none() && self.policy.lot_sizing_rule != LotSizingRule::Poq {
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
        if self.snapshot.capacity.is_none() {
            // A source gap or a shared POQ date can move release ahead of the need.
            order.mrp_start_date = order
                .mrp_start_date
                .map(|start| start.min(order.required_release_date));
        }
        Ok(())
    }

    fn plan_lots(
        &self,
        trigger: Trigger<'_>,
        trial: Option<Trial<'_>>,
        pool: &mut PoolState<'_>,
        rows: &mut PlanRows,
        orders: &mut Vec<PlannedOrder>,
        places: &mut Vec<Place>,
    ) -> Result<(), PlanError> {
        // A fence can move the release past expiry without changing the source.
        let (source, lots) = match trial {
            Some(selected) => selected,
            None => self.on(&trigger, rows)?,
        };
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
        pool.defer_queue_sort = true;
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
                trigger_type: trigger.trigger_type,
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
            };
            pool.add_lot(key, balance)?;
        }
        Ok(())
    }
}

#[cfg(test)]
thread_local! {
    static SOURCE_CHOICES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::NaiveDate;
    use rust_decimal::Decimal;

    use super::{PlanState, PoolState, SupplyBalance, replenishment};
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
    fn expiring_source_is_chosen_once_per_group() -> Result<(), PlanError> {
        let (mut b, item) = buy(0);
        b.buy(&item, 10);
        b.sale(&item, 1, 0);
        b.sale(&item, 2, 1);
        b.po(&item, 1, 6);
        let mut snapshot = b.build();
        snapshot.open_order_tolerance_days = Some(5);
        snapshot.policies[0].combine_days = 7;
        snapshot.sources[0].expiration_date = Some(day(0));

        super::SOURCE_CHOICES.set(0);
        let result = net(&snapshot)?;
        assert_eq!(result.planned_orders.len(), 2);
        assert_eq!(super::SOURCE_CHOICES.get(), 2);
        Ok(())
    }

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
        plan.prepare_pool(&mut pool, &snapshot.policies[0], &pool_id)?;
        let node = PoolNodeKey {
            item_id: snapshot.policies[0].item_id.clone(),
            site_location_id: snapshot.policies[0].site_location_id.clone(),
            demand_pool_id: pool_id,
        };
        super::super::material::run(
            &mut plan,
            &mut pool,
            &node,
            &snapshot.policies[0],
            routes.as_ref(),
            false,
            (snapshot.combine_start, snapshot.open_order_tolerance_days),
        )?;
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
    fn row_02_both_purchases_cover_the_sale() -> Result<(), PlanError> {
        let (mut b, item) = buy(5);
        b.sale(&item, 10, 2);
        let first = b.po(&item, 4, 4);
        let later = b.po(&item, 6, 30);
        let snapshot = b.build();
        let (pool, result) = single_pool(&snapshot)?;
        assert!(result.planned_orders.is_empty());
        assert_eq!(result.peggings.len(), 2);
        assert_soft(&result.peggings[0], ReqId(1), &first, 4, Some(day(4)), true);
        assert_soft(
            &result.peggings[1],
            ReqId(1),
            &later,
            6,
            Some(day(30)),
            true,
        );
        assert!(pool.queue.is_empty());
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
    fn row_04_distant_po_covers_the_sale_late() -> Result<(), PlanError> {
        let (mut b, item) = buy(2);
        b.sale(&item, 10, 2);
        let po = b.po(&item, 10, 30);
        let snapshot = b.build();
        let (pool, result) = single_pool(&snapshot)?;
        assert!(result.planned_orders.is_empty());
        assert_eq!(result.peggings.len(), 1);
        assert_soft(&result.peggings[0], ReqId(1), &po, 10, Some(day(30)), true);
        assert!(pool.queue.is_empty());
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
    fn surplus_precedes_a_distant_po_and_leaves_six_units_free() -> Result<(), PlanError> {
        let (mut b, item) = buy(2);
        b.sale(&item, 4, 2);
        b.sale(&item, 17, 6);
        let later = b.po(&item, 17, 9);
        let mut snapshot = b.build();
        snapshot.sources[0].min_order_qty = Decimal::TEN;
        let (pool, result) = single_pool(&snapshot)?;
        assert_eq!(result.planned_orders.len(), 1);
        let first = &result.planned_orders[0];
        assert_eq!(first.quantity, Decimal::TEN);
        assert_eq!(result.peggings.len(), 3);
        assert_soft(
            &result.peggings[1],
            ReqId(2),
            &SupplyRef::Planned(first.id),
            6,
            Some(day(6)),
            false,
        );
        assert_soft(
            &result.peggings[2],
            ReqId(2),
            &later,
            11,
            Some(day(9)),
            true,
        );
        assert_eq!(pool.supplies[&later].remaining_qty, Decimal::from(6));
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
        let last = b.po(&item, 10, 6);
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
        assert!(result.planned_orders.is_empty());
        assert_soft(&result.peggings[4], ReqId(1), &last, 2, Some(day(6)), true);
        assert_soft(&result.peggings[5], ReqId(2), &last, 3, Some(day(6)), true);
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

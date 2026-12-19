//! Chronological assignment and replenishment (section 4.3, item 4).

use std::collections::BTreeMap;
use std::ops::Range;

use chrono::NaiveDate;
use rust_decimal::Decimal;

use super::{
    PlanState,
    state::{DemandRank, PoolState, Priority, SupplyBalance},
};
use crate::{
    AllocationKind, ExtKey, ItemPlanningPolicy, ItemSource, LotSizingRule, OrderType, Pegging,
    PlanError, PlannedOrder, PoolNodeKey, ProposalId, Requirement, SourceType, SupplyRef,
    TriggerKind,
    lot_sizing::{self, LotBounds},
    qty,
    schedule::{CalendarIndex, Route, Schedule},
};

/// The selected route and legal lot sizes shared by the pools of a node.
#[derive(Debug)]
pub(super) struct Replenishment<'a> {
    source: &'a ItemSource,
    route: Route<'a>,
    bounds: LotBounds,
    policy: &'a ItemPlanningPolicy,
    intercompany: bool,
}

/// Resolve the route shared by demand, reorder point and safety stock proposals.
pub(super) fn replenishment<'a>(
    policy: &'a ItemPlanningPolicy,
    source: Option<&'a ItemSource>,
    calendars: &CalendarIndex<'a>,
    subsidiaries: &BTreeMap<&ExtKey, &ExtKey>,
) -> Result<Option<Replenishment<'a>>, PlanError> {
    // Engineering holds allow only existing supply, even with an active MRP source.
    if !policy.replenishes_stock() {
        return Ok(None);
    }
    let Some(source) = source else {
        unreachable!(
            "validated replenishment node has no source: {:?}",
            policy.item_id
        );
    };
    let intercompany = source
        .src_site_location_id
        .as_ref()
        .is_some_and(|origin| subsidiaries[origin] != subsidiaries[&source.site_location_id]);
    Ok(Some(Replenishment {
        source,
        route: calendars.for_source(source)?,
        bounds: lot_sizing::validate(source)?,
        policy,
        intercompany,
    }))
}

/// Assign free supply in need order, replenishing individual shortages only for MRP.
pub(super) fn run(
    plan: &mut PlanState<'_>,
    pool: &mut PoolState<'_>,
    requirements: Range<usize>,
    route: Option<&Replenishment<'_>>,
    floor: Option<&PoolNodeKey>,
) -> Result<(), PlanError> {
    // ROP alone controls orders at a reorder-point node, even with a hard floor.
    let route = route.filter(|r| r.policy.mrp_enabled());
    let refill = route.zip(floor);
    let mut day = plan.as_of_date;
    for i in requirements.clone() {
        let date = plan.result.requirements[i].need_date;
        // A breach can start only at opening or after consumption. Give all
        // requirements due through that day first claim on the free stock.
        if let Some((route, node)) = refill
            && date > day
        {
            route.refill(plan, pool, node, day, i..requirements.end)?;
            day = date;
        }
        let result = &mut plan.result;
        let requirement = &result.requirements[i];
        let mut need = Need {
            requirement,
            open: pool.open_qty[&requirement.id],
            pegs: &mut result.peggings,
        };
        if need.open.is_zero() {
            continue;
        }
        need.consume_through(pool, Some(requirement.need_date))?;
        if !need.open.is_zero() {
            // The schedule is fixed for this need even as successive receipts reduce it.
            let schedule = attainable_schedule(route, requirement.need_date)?;
            let attainable_day = schedule.map(|s| s.available_date);
            need.consume_through(pool, attainable_day)?;
            if !need.open.is_zero()
                && let (Some(route), Some(schedule)) = (route, schedule)
            {
                route.propose(
                    schedule,
                    route.lots(
                        need.open,
                        floor.map_or(Decimal::ZERO, |_| route.policy.safety_stock_qty),
                        date,
                        &result.requirements[i + 1..requirements.end],
                        pool,
                        0,
                    )?,
                    Trigger {
                        node: &requirement.node,
                        kind: TriggerKind::MrpShortage,
                        key: &plan.requirement_keys[&requirement.id],
                        priority: pool.requirement_priority[&requirement.id],
                    },
                    pool,
                    &mut plan.next_proposal,
                    &mut result.planned_orders,
                )?;
                // All older supply through this day was exhausted above.
                need.consume_through(pool, attainable_day)?;
                assert!(
                    need.open.is_zero(),
                    "lot split must cover the entire shortage"
                );
            }
        }
        pool.open_qty.insert(requirement.id, need.open);
    }
    if let Some((route, node)) = refill {
        route.refill(plan, pool, node, day, requirements.end..requirements.end)?;
    }
    Ok(())
}

// None means that waiting for existing supply has no upper bound.
fn attainable_schedule(
    route: Option<&Replenishment<'_>>,
    need_date: NaiveDate,
) -> Result<Option<Schedule>, PlanError> {
    route.map(|r| r.schedule(need_date)).transpose()
}

/// The unassigned part of a single requirement, separate from its coverage fields.
struct Need<'a> {
    requirement: &'a Requirement,
    open: Decimal,
    pegs: &'a mut Vec<Pegging>,
}

impl Need<'_> {
    fn consume_through(
        &mut self,
        pool: &mut PoolState<'_>,
        limit: Option<NaiveDate>,
    ) -> Result<(), PlanError> {
        while self.open > Decimal::ZERO {
            let queue = if pool.future_receipt_first(self.requirement) {
                &mut pool.beyond_horizon
            } else {
                &mut pool.queue
            };
            let Some(key) = queue.front() else { break };
            let Some(balance) = pool.supplies.get_mut(key) else {
                unreachable!("queued supply {key:?} has no balance");
            };
            if limit.is_some_and(|day| balance.netting_date > Some(day)) {
                break;
            }
            self.take(key, balance)?;
            // Explosion uses the whole lot. The first regular peg in need order
            // sets its priority, even when part of the refill stays in reserve.
            if let SupplyRef::Planned(id) = key
                && pool.proposal_priority[id].1 == DemandRank::SafetyStockRefill
            {
                let priority = pool.requirement_priority[&self.requirement.id];
                if priority.1 == DemandRank::Regular {
                    pool.proposal_priority.insert(*id, priority);
                }
            }
            if balance.remaining_qty.is_zero() {
                queue.pop_front();
            }
        }
        Ok(())
    }

    fn take(&mut self, key: &SupplyRef, supply: &mut SupplyBalance<'_>) -> Result<(), PlanError> {
        let quantity = self.open.min(supply.remaining_qty);
        assert!(
            quantity > Decimal::ZERO && !supply.uncertain,
            "soft match requires positive demand and usable supply {key:?}"
        );
        self.open = qty::checked_sub(self.open, quantity)?;
        supply.remaining_qty = qty::checked_sub(supply.remaining_qty, quantity)?;
        self.pegs.push(Pegging {
            requirement_id: self.requirement.id,
            allocation_kind: AllocationKind::Soft,
            allocation_line_id: None,
            supply: key.clone(),
            effective_avail_date: supply.netting_date,
            supply_uncertain: false,
            pegged_qty: quantity,
            is_late: supply
                .netting_date
                .is_some_and(|date| date > self.requirement.need_date),
        });
        Ok(())
    }
}

struct Trigger<'a> {
    node: &'a PoolNodeKey,
    kind: TriggerKind,
    key: &'a str,
    priority: Priority,
}

struct Lots {
    quantities: Vec<Decimal>,
    // A POQ split can include both inherited refills and the local floor.
    customer_peak: Option<Decimal>,
}

impl Replenishment<'_> {
    fn schedule(&self, need_date: NaiveDate) -> Result<Schedule, PlanError> {
        let gr = self.policy.gr_processing_days;
        let required = self.route.backward(need_date, gr)?;
        self.route
            .schedule_release(required, gr, self.policy.planning_time_fence_days)
    }

    // ROP and an immediate safety refill have no earlier requested date.
    // Preserve the first feasible unfenced release as their ideal release.
    fn fence_earliest(&self, earliest: Schedule) -> Result<Schedule, PlanError> {
        if self.policy.planning_time_fence_days == 0 {
            return Ok(earliest);
        }
        self.route.schedule_release(
            earliest.required_release_date,
            self.policy.gr_processing_days,
            self.policy.planning_time_fence_days,
        )
    }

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
            unreachable!("validated ROP policy must have a reorder point");
        };
        // After hard matches the queue contains only free stock and dependable
        // receipts within the calculation horizon. Future needs have no claim yet.
        let mut position = Decimal::ZERO;
        for key in &pool.queue {
            position = qty::checked_add(position, pool.supplies[key].remaining_qty)?;
        }
        for row in &plan.result.requirements[requirements] {
            if row.need_date > plan.as_of_date {
                break;
            }
            position = qty::checked_sub(position, pool.open_qty[&row.id])?;
        }
        if position > point {
            return Ok(());
        }
        let target = match policy.lot_sizing_rule {
            LotSizingRule::Foq => {
                let Some(fixed) = policy.fixed_order_qty else {
                    unreachable!("validated FOQ policy must have a fixed quantity");
                };
                fixed
            }
            LotSizingRule::MinMax => {
                let Some(max) = policy.max_stock_qty else {
                    unreachable!("validated min/max policy must have a stock maximum");
                };
                qty::checked_sub(max, position)?
            }
            _ => unreachable!("validated ROP policy must use FOQ or min/max"),
        };
        let schedule = self
            .route
            .forward(plan.as_of_date, policy.gr_processing_days)?;
        self.propose(
            self.fence_earliest(schedule)?,
            Lots {
                quantities: self.bounds.split(target)?,
                customer_peak: None,
            },
            Trigger {
                node,
                kind: TriggerKind::RopTrigger,
                key: &format!("rop:{}", policy.durable_key),
                priority: (0, DemandRank::Regular),
            },
            pool,
            &mut plan.next_proposal,
            &mut plan.result.planned_orders,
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
        // Count free receipts through the refill due date, leaving them
        // available to subsequent needs and out of the POQ lookahead.
        let mut gap = policy.safety_stock_qty;
        let mut counted = 0;
        let mut net_through = |limit| -> Result<bool, PlanError> {
            while let Some(key) = pool.queue.get(counted) {
                let balance = &pool.supplies[key];
                if balance.netting_date > Some(limit) {
                    break;
                }
                counted += 1;
                if balance.remaining_qty >= gap {
                    return Ok(true);
                }
                gap = qty::checked_sub(gap, balance.remaining_qty)?;
            }
            Ok(false)
        };
        if net_through(day)? {
            return Ok(());
        }
        let earliest = self
            .route
            .forward(plan.as_of_date, policy.gr_processing_days)?;
        let schedule = if day <= earliest.available_date {
            self.fence_earliest(earliest)?
        } else {
            self.schedule(day)?
        };
        if net_through(schedule.available_date)? {
            return Ok(());
        }
        self.propose(
            schedule,
            self.lots(
                gap,
                Decimal::ZERO,
                day,
                &plan.result.requirements[following],
                pool,
                counted,
            )?,
            Trigger {
                node,
                kind: TriggerKind::SafetyStockRefill,
                key: &format!("safety:{}\0{day}", policy.durable_key),
                priority: (0, DemandRank::SafetyStockRefill),
            },
            pool,
            &mut plan.next_proposal,
            &mut plan.result.planned_orders,
        )
    }

    fn lots(
        &self,
        target: Decimal,
        floor: Decimal,
        day: NaiveDate,
        following: &[Requirement],
        pool: &PoolState<'_>,
        counted: usize,
    ) -> Result<Lots, PlanError> {
        let policy = self.policy;
        let mut customer_peak = None;
        let quantities = match policy.lot_sizing_rule {
            LotSizingRule::L4l => self.bounds.split(target),
            LotSizingRule::Foq => {
                let Some(fixed) = policy.fixed_order_qty else {
                    unreachable!("validated FOQ policy must have a fixed quantity");
                };
                self.bounds.split_fixed(target, fixed)
            }
            LotSizingRule::Poq => {
                let Some(days) = policy.period_order_days else {
                    unreachable!("validated POQ policy must have a period length");
                };
                // The target already accounts for free stock and receipts
                // through the attainable date, including any pending refill.
                let mut deficit = target;
                let mut peak = deficit;
                let mut regular_deficit = target;
                let mut regular_peak = regular_deficit;
                let mut receipts = pool
                    .queue
                    .iter()
                    .skip(counted)
                    .map(|key| &pool.supplies[key])
                    .peekable();
                let mut future = pool
                    .beyond_horizon
                    .iter()
                    .map(|key| {
                        let balance = &pool.supplies[key];
                        (balance.netting_date, balance.remaining_qty)
                    })
                    .peekable();
                for row in following {
                    if (row.need_date - day).num_days() >= i64::from(days) {
                        break;
                    }
                    // Only demand can raise the peak. Count each receipt once, before
                    // same-day demand, and carry any negative deficit forward as stock.
                    while let Some(receipt) =
                        receipts.next_if(|s| s.netting_date <= Some(row.need_date))
                    {
                        deficit = qty::checked_sub(deficit, receipt.remaining_qty)?;
                        regular_deficit = qty::checked_sub(regular_deficit, receipt.remaining_qty)?;
                    }
                    // Only the portion covering a retained input can reduce the
                    // lot. Keep any balance for the next such input in the window.
                    let mut open = pool.open_qty[&row.id];
                    if pool.future_inputs.contains(&row.demand) {
                        while open > Decimal::ZERO
                            && let Some((date, left)) = future.peek_mut()
                            && *date <= Some(row.need_date)
                        {
                            let take = open.min(*left);
                            open = qty::checked_sub(open, take)?;
                            *left = qty::checked_sub(*left, take)?;
                            if left.is_zero() {
                                future.next();
                            }
                        }
                    }
                    deficit = qty::checked_add(deficit, open)?;
                    peak = peak.max(deficit);
                    // A parent's refill increases the lot target without promoting its inputs.
                    if pool.requirement_priority[&row.id].1 == DemandRank::Regular {
                        regular_deficit = qty::checked_add(regular_deficit, open)?;
                        regular_peak = regular_peak.max(regular_deficit);
                    }
                }
                // The constant floor shifts the whole window by the same amount.
                if regular_peak < peak || !floor.is_zero() {
                    customer_peak = Some(regular_peak);
                }
                self.bounds.split(qty::checked_add(peak, floor)?)
            }
            LotSizingRule::MinMax => unreachable!("min/max requires reorder-point planning"),
        }?;
        Ok(Lots {
            quantities,
            customer_peak,
        })
    }

    fn propose(
        &self,
        schedule: Schedule,
        lots: Lots,
        trigger: Trigger<'_>,
        pool: &mut PoolState<'_>,
        next: &mut ProposalId,
        orders: &mut Vec<PlannedOrder>,
    ) -> Result<(), PlanError> {
        let source = self.source;
        // A fence can push the release beyond a supplied snapshot's horizon.
        crate::validate::route_dates(source, schedule.release_date, schedule.release_date)?;
        let order_type = match source.source_type {
            SourceType::Buy => OrderType::Purchase,
            SourceType::Make => OrderType::Work,
            SourceType::Transfer => OrderType::Transfer,
        };
        let mut customer_remaining = lots.customer_peak;
        for (split_index, quantity) in (1..).zip(lots.quantities) {
            let id = *next;
            next.0 += 1;
            let mut priority = trigger.priority;
            if let Some(remaining) = customer_remaining {
                if remaining <= Decimal::ZERO {
                    priority.1 = DemandRank::SafetyStockRefill;
                } else {
                    customer_remaining = Some(qty::checked_sub(remaining, quantity)?);
                }
            }
            pool.proposal_priority.insert(id, priority);
            orders.push(PlannedOrder {
                id,
                node: trigger.node.clone(),
                item_source_id: source.id.clone(),
                order_type,
                intercompany: self.intercompany,
                vendor_id: source.vendor_id.clone(),
                src_site_location_id: source.src_site_location_id.clone(),
                bom_id: source.bom_id.clone(),
                bom_revision_id: source.bom_revision_id.clone(),
                split_index,
                quantity,
                required_release_date: schedule.required_release_date,
                release_date: schedule.release_date,
                receipt_date: schedule.receipt_date,
                available_date: schedule.available_date,
                projected_available_date: None,
                past_due: schedule.past_due,
                trigger_kind: trigger.kind,
            });
            let key = SupplyRef::Planned(id);
            let balance = SupplyBalance {
                durable_key: if trigger.key.is_empty() {
                    Default::default()
                } else {
                    format!("{}\0lot:{split_index:010}", trigger.key).into()
                },
                receipt: None,
                remaining_qty: quantity,
                netting_date: Some(schedule.available_date),
                uncertain: false,
            };
            pool.add_lot(key, balance);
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
        Action, ActionTarget, AllocationKind, ExtKey, LotSizingRule, OrderType, Pegging, PlanError,
        PlanningMethod, PlanningResult, PlanningSnapshot, PoolNodeKey, ProposalId, ReqId,
        SupplyRef, TriggerKind,
        fixture::{SnapshotBuilder, day},
        graph,
        net::tests::net,
        schedule::CalendarIndex,
        validate,
    };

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
        let mut plan = PlanState::new(snapshot, &graph::build(snapshot)?, &calendars)?;
        let Some((_, mut pool)) = plan.pending.values_mut().find_map(BTreeMap::pop_first) else {
            unreachable!("fixture needs one pool");
        };
        let route = replenishment(
            &snapshot.policies[0],
            snapshot.sources.first(),
            &calendars,
            &BTreeMap::new(),
        )?;
        let requirements = plan.prepare_pool(&mut pool, &snapshot.policies[0])?;
        run(&mut plan, &mut pool, requirements, route.as_ref(), None)?;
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
        assert_eq!(peg.allocation_kind, AllocationKind::Soft);
        assert_eq!(peg.allocation_line_id, None);
        assert_eq!(&peg.supply, supply);
        assert_eq!(peg.pegged_qty, Decimal::from(quantity));
        assert_eq!(peg.effective_avail_date, date);
        assert_eq!(peg.is_late, late);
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
    fn row_04_on_time_proposal_leaves_distant_po_unassigned() -> Result<(), PlanError> {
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
    fn row_08_free_stock_completes_a_blocked_reservation_without_buying() -> Result<(), PlanError> {
        let (mut b, item) = buy(2);
        let sale = b.sale(&item, 10, 2);
        let free = b.free_stock(&item, 4);
        let blocked = b.blocked_inventory(&item, 6);
        b.hard_allocation(&blocked, &sale, 6);
        let result = net(&b.build())?;
        assert_eq!(result.peggings.len(), 2);
        let hard = &result.peggings[0];
        assert_eq!(hard.allocation_kind, AllocationKind::Hard);
        assert_eq!(hard.supply, blocked);
        assert!(hard.supply_uncertain);
        assert_eq!(hard.pegged_qty, Decimal::from(6));
        assert_soft(&result.peggings[1], ReqId(1), &free, 4, None, false);
        assert!(result.planned_orders.is_empty());
        assert_eq!(result.actions.len(), 1);
        assert_eq!(result.actions[0].action, Action::BlockedReservation);
        assert_eq!(
            result.actions[0].target,
            ActionTarget::Requirement(ReqId(1))
        );
        Ok(())
    }

    #[test]
    fn row_08_unreserved_overdue_po_cannot_cover_the_shortfall() -> Result<(), PlanError> {
        let (mut b, item) = buy(2);
        b.sale(&item, 10, 2);
        let free = b.free_stock(&item, 4);
        let overdue = b.po(&item, 6, -1);
        let snapshot = b.build();
        let (pool, result) = single_pool(&snapshot)?;
        assert_eq!(pool.uncertain, [overdue]);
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
            assert_eq!(order.id, ProposalId(id));
            assert_eq!(u64::from(order.split_index), id);
            assert_eq!(order.quantity, Decimal::from(ordered));
            assert_eq!(order.node, item);
            assert_eq!(order.order_type, OrderType::Purchase);
            assert_eq!(order.item_source_id, snapshot.sources[0].id);
            assert_eq!(order.vendor_id, snapshot.sources[0].vendor_id);
            assert!(!order.intercompany);
            assert_eq!(order.trigger_kind, TriggerKind::MrpShortage);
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
        let last = SupplyRef::Planned(ProposalId(3));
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
        assert_eq!(result.planned_orders.len(), 2);
        assert_soft(
            &result.peggings[4],
            ReqId(1),
            &SupplyRef::Planned(ProposalId(1)),
            2,
            Some(day(5)),
            true,
        );
        assert_soft(
            &result.peggings[5],
            ReqId(2),
            &SupplyRef::Planned(ProposalId(2)),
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
        let first = SupplyRef::Planned(ProposalId(1));
        let second = SupplyRef::Planned(ProposalId(2));
        for key in [&second, &first] {
            pool.add_lot(
                key.clone(),
                SupplyBalance {
                    durable_key: Default::default(),
                    receipt: None,
                    remaining_qty: Decimal::ONE,
                    netting_date: Some(day(3)),
                    uncertain: false,
                },
            );
        }
        assert_eq!(pool.queue, [po, first, second]);
        Ok(())
    }

    #[test]
    fn pools_share_proposal_ids_but_only_unreserved_supply_can_be_reused() -> Result<(), PlanError>
    {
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
        assert_eq!(common.id, ProposalId(1));
        assert_eq!(common.quantity, Decimal::TWO);
        assert_eq!(isolated.node, project);
        assert_eq!(isolated.id, ProposalId(2));
        assert_eq!(isolated.quantity, Decimal::TWO);
        assert_eq!(result.peggings.len(), 4);
        assert_eq!(result.peggings[0].allocation_kind, AllocationKind::Hard);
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
    fn make_proposal_uses_the_effective_source_and_selected_revision() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("assembly");
        let revision = b.bom(&item);
        let make = b.make(&item, &revision, 3);
        b.buy(&item, 1);
        b.buy(&item, 2);
        b.sale(&item, 5, 8);
        let mut snapshot = b.build();
        snapshot.sources[1].active = false;
        snapshot.sources[2].expiration_at = Some(day(-1));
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

//! Record the needs and links used to place lots in free hours.
use std::sync::Arc;

use chrono::NaiveDate;
use rust_decimal::Decimal;

use super::{
    PlanState,
    soft::sales_or_forecast,
    state::{DemandRank, PoolState, Priority},
};
use crate::{
    EnabledSupply, Pegging, PeggingType, PlannedOrder, PlannedOrderId, PoolNodeKey, ReqId,
    SupplyRef, TriggerType,
};

/// Place of a planned or real lot in its group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Place {
    /// Day of the first need of the group, not before Day 0.
    pub(crate) first_day: NaiveDate,
    pub(crate) trigger_type: TriggerType,
}

/// What a later step or a later run needs to know about one lot.
#[derive(Debug)]
pub(crate) struct LotPlan {
    pub(crate) node: Arc<PoolNodeKey>,
    pub(crate) place: Place,
    /// Earliest real need that does not wait for a planned lot.
    pub(crate) need: Option<NaiveDate>,
    /// Whether the lot covers a sale or a forecast directly.
    pub(crate) direct: bool,
}

/// Priority that the parts of a lot inherit.
pub(super) fn priority(pool: &PoolState<'_>, order: &PlannedOrder) -> Priority {
    match pool.planned_order_priority.get(&order.id) {
        Some(&priority) => priority,
        None if order.trigger_type == TriggerType::RopTrigger => (0, DemandRank::Regular),
        // A split for a period can leave a whole lot for the floor without a peg.
        None => (0, DemandRank::SafetyStockRefill),
    }
}

/// Records the lots of a pool, the needs behind them and the links between lots.
pub(super) fn record(
    plan: &mut PlanState<'_>,
    pool: &PoolState<'_>,
    node: &Arc<PoolNodeKey>,
    safety: bool,
) {
    let before = plan.completed.len();
    let Some(first) = plan.result.planned_orders.first().map(|order| order.id) else {
        return;
    };
    for place in &plan.places {
        plan.lots.push(LotPlan {
            node: node.clone(),
            place: *place,
            // A reorder lot has no need date and takes Day 0.
            need: match place.trigger_type {
                TriggerType::MrpShortage => None,
                TriggerType::SafetyStockRefill | TriggerType::RopTrigger => Some(place.first_day),
            },
            direct: false,
        });
    }
    if !plan.with_capacity {
        return;
    }
    let mut link = |row: &crate::Requirement, id: PlannedOrderId| {
        let lot = &mut plan.lots[id.slot()];
        if lot.place.trigger_type == TriggerType::RopTrigger {
            return;
        }
        if let Some(EnabledSupply::PlannedOrder(parent)) = row.enables_supply {
            plan.links.push((parent, id));
            return;
        }
        let real = pool.real_rows.get(&row.id);
        let need = real.map_or(row.need_date, |real| real.need_date);
        // A later sale can use a lot due earlier to restore safety stock.
        let need = if safety && sales_or_forecast(row) {
            plan.result.planned_orders[id.slot() - first.slot()]
                .mrp_due_date
                .map_or(need, |due| due.min(need))
        } else {
            need
        };
        lot.need = Some(lot.need.map_or(need, |day| day.min(need)));
    };
    for peg in &plan.result.peggings {
        if let SupplyRef::Planned(id) = peg.supply {
            link(
                &plan.result.requirements[peg.requirement_id.slot() - before],
                id,
            );
        }
    }
    // A refill belongs to the needs of its day.
    let refills = plan.places.iter().zip(first.0..);
    for (place, id) in
        refills.filter(|(place, _)| place.trigger_type == TriggerType::SafetyStockRefill)
    {
        let rows = &plan.result.requirements;
        let start = rows.partition_point(|row| row.need_date < place.first_day);
        for row in rows[start..]
            .iter()
            .take_while(|row| row.need_date == place.first_day)
        {
            link(row, PlannedOrderId(id));
        }
    }
    for peg in &plan.result.peggings {
        if let SupplyRef::Planned(id) = peg.supply {
            let row = &plan.result.requirements[peg.requirement_id.slot() - before];
            plan.lots[id.slot()].direct |= sales_or_forecast(row);
        }
    }
}

/// Returns a soft peg. Propagation settles whether it is late.
pub(super) fn soft_peg(
    requirement_id: ReqId,
    supply: SupplyRef,
    effective_avail_date: Option<NaiveDate>,
    pegged_qty: Decimal,
) -> Pegging {
    Pegging {
        requirement_id,
        pegging_type: PeggingType::Soft,
        allocation_line_id: None,
        supply,
        effective_avail_date,
        supply_uncertain: false,
        pegged_qty,
        late: false,
    }
}

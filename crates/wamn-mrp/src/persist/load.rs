//! Reconstruct the engine's typed references from a consistent view of the ledgers.

use std::collections::BTreeMap;

use mrp_core::{
    ActionMessage, ActionTarget, ActionType, DemandRef, EnabledSupply, ExtKey, OrderType, Pegging,
    PeggingType, PlannedOrder, PlannedOrderId, PlanningResult, ReqId, Requirement, SupplyRef,
    SupplyType, TriggerType,
};
use sqlx::PgPool;
use uuid::Uuid;

use super::{Code, Message, Need, Order, Peg, lookup};
use crate::{
    Error, error,
    extract::{key, node},
};

struct LocalIds {
    orders: BTreeMap<Uuid, PlannedOrderId>,
    needs: BTreeMap<Uuid, ReqId>,
}

impl LocalIds {
    fn order(&self, r: Order) -> Result<PlannedOrder, Error> {
        Ok(PlannedOrder {
            id: lookup(&self.orders, r.id)?,
            node: node(r.item_id, r.site_location_id, r.demand_pool_id),
            item_source_id: key(r.item_source_id),
            order_type: OrderType::parse(&r.order_type)?,
            intercompany: r.intercompany,
            vendor_id: r.vendor_id.map(key),
            src_site_location_id: r.src_site_location_id.map(key),
            bom_id: r.bom_id.map(key),
            bom_revision_id: r.bom_revision_id.map(key),
            split_index: u32::try_from(r.split_index)
                .map_err(|_| error::invalid_result("negative split index"))?,
            quantity: r.quantity,
            required_release_date: r.required_release_date,
            release_date: r.release_date,
            receipt_date: r.receipt_date,
            available_date: r.available_date,
            projected_available_date: r.projected_available_date,
            past_due: r.past_due,
            trigger_type: TriggerType::parse(&r.trigger_type)?,
        })
    }

    fn need(&self, r: Need) -> Result<Requirement, Error> {
        let id = r.demand_id;
        let demand = match r.demand_type.as_str() {
            "sales_order_line" => DemandRef::SalesOrderLine(key(id)),
            "sales_order_line_release" => DemandRef::SalesOrderLineRelease(key(id)),
            "forecast" => DemandRef::Forecast(key(id)),
            "work_order_operation_line" => DemandRef::WorkOrderOperationLine(key(id)),
            "transfer_order_line" => DemandRef::TransferOrderLine(key(id)),
            "firm_planned_order_line" => DemandRef::FirmPlannedOrderLine(key(id)),
            "planned_work_order" => DemandRef::PlannedWorkOrder(lookup(&self.orders, id)?),
            "planned_transfer_order" => DemandRef::PlannedTransferOrder(lookup(&self.orders, id)?),
            other => return Err(error::unknown("demand type", other)),
        };
        let enables_supply = match (r.enables_supply_type.as_deref(), r.enables_supply_id) {
            (None, None) => None,
            (Some("work_order"), Some(id)) => Some(EnabledSupply::WorkOrder(key(id))),
            (Some("transfer_awaiting_dispatch"), Some(id)) => {
                Some(EnabledSupply::TransferAwaitingDispatch(key(id)))
            }
            (Some("firm_planned_order"), Some(id)) => {
                Some(EnabledSupply::FirmPlannedOrder(key(id)))
            }
            (Some("planned_order"), Some(id)) => {
                Some(EnabledSupply::PlannedOrder(lookup(&self.orders, id)?))
            }
            _ => return Err(error::invalid_result("invalid enabled supply reference")),
        };
        Ok(Requirement {
            id: lookup(&self.needs, r.id)?,
            node: node(r.item_id, r.site_location_id, r.demand_pool_id),
            demand,
            bom_operation_line_id: r.bom_operation_line_id.map(key),
            enables_supply,
            parent_requirement_id: r
                .parent_requirement_id
                .map(|id| lookup(&self.needs, id))
                .transpose()?,
            need_date: r.need_date,
            required_qty: r.required_qty,
            covered_on_time_qty: r.covered_on_time_qty,
            covered_late_qty: r.covered_late_qty,
            uncovered_qty: r.uncovered_qty,
            projected_coverage_date: r.projected_coverage_date,
            at_risk: r.at_risk,
        })
    }

    fn peg(&self, r: Peg, needs: &BTreeMap<Uuid, Requirement>) -> Result<Pegging, Error> {
        let requirement = needs
            .get(&r.requirement_id)
            .ok_or_else(|| error::invalid_result("missing pegged requirement"))?;
        let supply = match (
            SupplyType::parse(&r.supply_type)?,
            r.supply_id,
            r.supply_inventory_id,
        ) {
            (SupplyType::Inventory, None, None) => {
                SupplyRef::AggregatedInventory(requirement.node.clone())
            }
            (SupplyType::Inventory, None, Some(id)) => SupplyRef::HardInventory {
                inventory_id: ExtKey(id),
            },
            (SupplyType::PlannedOrder, Some(id), None) => {
                SupplyRef::Planned(lookup(&self.orders, id)?)
            }
            (supply_type, Some(id), None) => SupplyRef::External {
                supply_type,
                id: key(id),
            },
            _ => return Err(error::invalid_result("invalid peg supply reference")),
        };
        Ok(Pegging {
            requirement_id: requirement.id,
            pegging_type: PeggingType::parse(&r.pegging_type)?,
            allocation_line_id: r.allocation_line_id.map(key),
            supply,
            effective_avail_date: r.effective_avail_date,
            supply_uncertain: r.supply_uncertain,
            pegged_qty: r.pegged_qty,
            late: r.late,
        })
    }

    fn message(&self, r: Message) -> Result<ActionMessage, Error> {
        let target = match (r.target_type.as_str(), r.target_id) {
            ("node", None) => ActionTarget::Node,
            ("requirement", Some(id)) => ActionTarget::Requirement(lookup(&self.needs, id)?),
            ("purchase_order_line", Some(id)) => ActionTarget::PurchaseOrderLine(key(id)),
            ("purchase_order_line_release", Some(id)) => {
                ActionTarget::PurchaseOrderLineRelease(key(id))
            }
            ("work_order", Some(id)) => ActionTarget::WorkOrder(key(id)),
            ("transfer_order_line", Some(id)) => ActionTarget::TransferOrderLine(key(id)),
            ("firm_planned_order", Some(id)) => ActionTarget::FirmPlannedOrder(key(id)),
            ("planned_order", Some(id)) => ActionTarget::PlannedOrder(lookup(&self.orders, id)?),
            _ => return Err(error::invalid_result("invalid action target")),
        };
        Ok(ActionMessage {
            node: node(r.item_id, r.site_location_id, r.demand_pool_id),
            target,
            action_type: ActionType::parse(&r.action_type)?,
            scheduled_date: r.scheduled_date,
            suggested_date: r.suggested_date,
            scheduled_qty: r.scheduled_qty,
            suggested_qty: r.suggested_qty,
            reason: r.reason,
        })
    }
}

/// Reads a run in deterministic engine order with no output UUIDs.
///
/// [Uuid::now_v7] preserves creation order within the writer process. Ordering
/// each ledger by its ID therefore recovers the engine's one-based planned order and
/// requirement numbers and the original peg and action sequence. External keys
/// retain their original values.
///
/// # Errors
///
/// Returns an error on an unknown run, an invalid ledger link, or a database failure.
pub async fn load_run(pool: &PgPool, run: Uuid) -> Result<PlanningResult, Error> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    if sqlx::query("SELECT id FROM mrp_run WHERE id = $1")
        .bind(run)
        .fetch_optional(&mut *tx)
        .await?
        .is_none()
    {
        return Err(error::unknown_run(run));
    }
    let orders = Order::load(&mut tx, run).await?;
    let needs = Need::load(&mut tx, run).await?;
    let pegs = Peg::load(&mut tx, run).await?;
    let messages = Message::load(&mut tx, run).await?;
    tx.commit().await?;

    let ids = LocalIds {
        orders: orders
            .iter()
            .zip(1..)
            .map(|(r, n)| (r.id, PlannedOrderId(n)))
            .collect(),
        needs: needs
            .iter()
            .zip(1..)
            .map(|(r, n)| (r.id, ReqId(n)))
            .collect(),
    };
    let requirements = needs
        .into_iter()
        .map(|r| Ok((r.id, ids.need(r)?)))
        .collect::<Result<BTreeMap<_, _>, Error>>()?;
    Ok(PlanningResult {
        planned_orders: orders
            .into_iter()
            .map(|r| ids.order(r))
            .collect::<Result<_, _>>()?,
        peggings: pegs
            .into_iter()
            .map(|r| ids.peg(r, &requirements))
            .collect::<Result<_, _>>()?,
        requirements: requirements.into_values().collect(),
        actions: messages
            .into_iter()
            .map(|r| ids.message(r))
            .collect::<Result<_, _>>()?,
    })
}

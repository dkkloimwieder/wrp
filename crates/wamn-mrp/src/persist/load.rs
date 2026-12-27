//! Reconstruct the engine's typed references from a consistent view of the ledgers.

use std::collections::BTreeMap;

use mrp_core::{
    ActionMessage, ActionTarget, ActionType, DemandRef, EnabledSupply, ExtKey, OrderType, Pegging,
    PeggingType, PlannedOrder, PlannedOrderId, PlanningResult, ReqId, Requirement, SupplyRef,
    SupplyType, TriggerType,
};
use sqlx::PgPool;
use uuid::Uuid;

use super::{CenterLoad, Code, Message, Need, Order, OrderLoad, Peg, Supply, lookup};
use crate::{
    Error, error,
    extract::{key, node},
};

struct LocalIds {
    orders: BTreeMap<Uuid, (PlannedOrderId, OrderType)>,
    supplies: BTreeMap<Uuid, SupplyRef>,
    needs: BTreeMap<Uuid, ReqId>,
}

impl LocalIds {
    fn order(&self, r: Order) -> Result<PlannedOrder, Error> {
        let (id, order_type) = lookup(&self.orders, r.id)?;
        Ok(PlannedOrder {
            mrp_start_date: Some(r.mrp_start_date.unwrap_or(r.release_date)),
            mrp_due_date: Some(r.mrp_due_date.unwrap_or(r.available_date)),
            id,
            node: node(r.item_id, r.site_location_id, r.demand_pool_id),
            item_source_id: key(r.item_source_id),
            order_type,
            intercompany: r.intercompany,
            vendor_id: r.vendor_id.map(key),
            src_site_location_id: r.src_site_location_id.map(key),
            bom_id: r.bom_id.map(key),
            bom_revision_id: r.bom_revision_id.map(key),
            split_index: u32::try_from(r.split_index)
                .map_err(|_| error::invalid_result("negative split index"))?,
            quantity: r.quantity,
            start_qty: r.start_qty,
            required_release_date: r.required_release_date,
            release_date: r.release_date,
            receipt_date: r.receipt_date,
            available_date: r.available_date,
            projected_available_date: r.projected_available_date,
            past_due: r.past_due,
            trigger_type: TriggerType::parse(&r.trigger_type)?,
        })
    }

    fn supply(&self, r: Supply) -> Result<SupplyRef, Error> {
        let supply_type = SupplyType::parse(&r.supply_type)?;
        let missing = || error::invalid_result("missing supply key");
        let source = match supply_type {
            SupplyType::Inventory => {
                if let Some(id) = r.inventory_id {
                    return Ok(SupplyRef::HardInventory {
                        inventory_id: ExtKey(id),
                    });
                }
                let node = node(
                    r.item_id.ok_or_else(missing)?,
                    r.site_location_id.ok_or_else(missing)?,
                    r.demand_pool_id.ok_or_else(missing)?,
                );
                return Ok(match r.lot_id {
                    Some(id) => SupplyRef::LotInventory {
                        node,
                        lot_id: ExtKey(id),
                    },
                    None => SupplyRef::AggregatedInventory(node),
                });
            }
            SupplyType::PlannedOrder => {
                let (id, _) = lookup(&self.orders, r.planned_order_id.ok_or_else(missing)?)?;
                return Ok(SupplyRef::Planned(id));
            }
            SupplyType::PurchaseOrderLine => r.purchase_order_line_id,
            SupplyType::PurchaseOrderLineRelease => r.purchase_order_line_release_id,
            SupplyType::WorkOrder => r.work_order_id,
            SupplyType::TransferInTransit | SupplyType::TransferAwaitingDispatch => {
                r.transfer_order_line_id
            }
            SupplyType::FirmPlannedOrder => r.firm_planned_order_id,
        };
        Ok(SupplyRef::External {
            supply_type,
            id: key(source.ok_or_else(missing)?),
        })
    }

    fn enabled(&self, id: Uuid) -> Result<EnabledSupply, Error> {
        Ok(match lookup(&self.supplies, id)? {
            SupplyRef::External {
                supply_type: SupplyType::WorkOrder,
                id,
            } => EnabledSupply::WorkOrder(id),
            SupplyRef::External {
                supply_type: SupplyType::TransferAwaitingDispatch,
                id,
            } => EnabledSupply::TransferAwaitingDispatch(id),
            SupplyRef::External {
                supply_type: SupplyType::FirmPlannedOrder,
                id,
            } => EnabledSupply::FirmPlannedOrder(id),
            SupplyRef::Planned(id) => EnabledSupply::PlannedOrder(id),
            _ => return Err(error::invalid_result("invalid enabled supply reference")),
        })
    }

    fn need(&self, r: Need) -> Result<Requirement, Error> {
        let demand = if let Some(id) = r.demand_sales_order_line_id {
            DemandRef::SalesOrderLine(key(id))
        } else if let Some(id) = r.demand_sales_order_line_release_id {
            DemandRef::SalesOrderLineRelease(key(id))
        } else if let Some(id) = r.demand_forecast_id {
            DemandRef::Forecast(key(id))
        } else if let Some(id) = r.demand_work_order_operation_line_id {
            DemandRef::WorkOrderOperationLine(key(id))
        } else if let Some(id) = r.demand_transfer_order_line_id {
            DemandRef::TransferOrderLine(key(id))
        } else if let Some(id) = r.demand_firm_planned_order_line_id {
            DemandRef::FirmPlannedOrderLine(key(id))
        } else if let Some(id) = r.demand_planned_order_id {
            match lookup(&self.orders, id)? {
                (id, OrderType::Work) => DemandRef::PlannedWorkOrder(id),
                (id, OrderType::Transfer) => DemandRef::PlannedTransferOrder(id),
                (_, OrderType::Purchase) => {
                    return Err(error::invalid_result(
                        "a planned purchase cannot create demand",
                    ));
                }
            }
        } else {
            return Err(error::invalid_result("missing demand key"));
        };
        let enables_supply = r.enables_supply_id.map(|id| self.enabled(id)).transpose()?;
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

    fn peg(&self, r: Peg) -> Result<Pegging, Error> {
        Ok(Pegging {
            requirement_id: lookup(&self.needs, r.requirement_id)?,
            pegging_type: PeggingType::parse(&r.pegging_type)?,
            allocation_line_id: r.allocation_line_id.map(key),
            supply: lookup(&self.supplies, r.supply_id)?,
            effective_avail_date: r.effective_avail_date,
            supply_uncertain: r.supply_uncertain,
            pegged_qty: r.pegged_qty,
            late: r.late,
        })
    }

    fn message(&self, r: Message) -> Result<ActionMessage, Error> {
        let message_node = node(r.item_id, r.site_location_id, r.demand_pool_id);
        let target = match (r.requirement_id, r.supply_id) {
            (None, None) => ActionTarget::ItemSitePool,
            (Some(id), None) => ActionTarget::Requirement(lookup(&self.needs, id)?),
            (None, Some(id)) => match lookup(&self.supplies, id)? {
                SupplyRef::LotInventory { node, lot_id } => {
                    if node != message_node {
                        return Err(error::invalid_result(
                            "lot inventory node differs from message node",
                        ));
                    }
                    ActionTarget::LotInventory(lot_id)
                }
                SupplyRef::Planned(id) => ActionTarget::PlannedOrder(id),
                SupplyRef::External { supply_type, id } => match supply_type {
                    SupplyType::PurchaseOrderLine => ActionTarget::PurchaseOrderLine(id),
                    SupplyType::PurchaseOrderLineRelease => {
                        ActionTarget::PurchaseOrderLineRelease(id)
                    }
                    SupplyType::WorkOrder => ActionTarget::WorkOrder(id),
                    SupplyType::TransferInTransit => ActionTarget::TransferInTransit(id),
                    SupplyType::TransferAwaitingDispatch => {
                        ActionTarget::TransferAwaitingDispatch(id)
                    }
                    SupplyType::FirmPlannedOrder => ActionTarget::FirmPlannedOrder(id),
                    _ => return Err(error::invalid_result("invalid external target")),
                },
                _ => {
                    return Err(error::invalid_result(
                        "an inventory message target requires a lot",
                    ));
                }
            },
            _ => return Err(error::invalid_result("invalid action target")),
        };
        Ok(ActionMessage {
            node: message_node,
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
    let detail = OrderLoad::load(&mut tx, run).await?;
    let totals = CenterLoad::load(&mut tx, run).await?;
    let supplies = Supply::load(&mut tx, run).await?;
    let needs = Need::load(&mut tx, run).await?;
    let pegs = Peg::load(&mut tx, run).await?;
    let messages = Message::load(&mut tx, run).await?;
    tx.commit().await?;

    let mut ids = LocalIds {
        supplies: BTreeMap::new(),
        orders: orders
            .iter()
            .zip(1..)
            .map(|(r, n)| Ok((r.id, (PlannedOrderId(n), OrderType::parse(&r.order_type)?))))
            .collect::<Result<_, Error>>()?,
        needs: needs
            .iter()
            .zip(1..)
            .map(|(r, n)| (r.id, ReqId(n)))
            .collect(),
    };
    for row in supplies {
        ids.supplies.insert(row.id, ids.supply(row)?);
    }
    Ok(PlanningResult {
        planned_order_loads: detail
            .into_iter()
            .map(|r| {
                Ok(mrp_core::PlannedOrderLoad {
                    planned_order_id: lookup(&ids.orders, r.planned_order_id)?.0,
                    bom_operation_id: key(r.bom_operation_id),
                    work_center_id: key(r.work_center_id),
                    load_date: r.load_date,
                    load_s: r.load_s,
                })
            })
            .collect::<Result<_, Error>>()?,
        capacity_loads: totals
            .into_iter()
            .map(|r| mrp_core::CapacityLoad {
                work_center_id: key(r.work_center_id),
                load_date: r.load_date,
                capacity_s: r.capacity_s,
                existing_s: r.existing_s,
                load_s: r.load_s,
            })
            .collect(),
        planned_orders: orders
            .into_iter()
            .map(|r| ids.order(r))
            .collect::<Result<_, _>>()?,
        peggings: pegs
            .into_iter()
            .map(|r| ids.peg(r))
            .collect::<Result<_, _>>()?,
        requirements: needs
            .into_iter()
            .map(|r| ids.need(r))
            .collect::<Result<_, _>>()?,
        actions: messages
            .into_iter()
            .map(|r| ids.message(r))
            .collect::<Result<_, _>>()?,
    })
}

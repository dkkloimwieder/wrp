//! Derive component and dispatch needs from new lots in creation order (section 4.3).

use std::ops::Range;

use chrono::NaiveDate;
use rust_decimal::Decimal;

use super::{
    Catalog, PlanRows, PlanState,
    soft::Routes,
    state::{DemandRank, PendingDemand, PendingNodes, PoolState, Priority},
};
use crate::{
    DemandOccurrence, DemandRef, EnabledSupply, ItemSource, NodeKey, OrderType, PlanError,
    PlannedOrder, PoolNodeKey, ReqId, SupplyRef, TriggerType, error, graph::Dependencies, qty,
};

/// Expand only orders created by this pool, once per lot regardless of peg count.
pub(super) fn run(
    plan: &mut PlanState<'_>,
    pool: &PoolState<'_>,
    new_orders: Range<usize>,
    catalog: &Catalog<'_>,
    dependencies: &Dependencies,
    routes: &Routes<'_>,
) -> Result<(), PlanError> {
    for order in &plan.result.planned_orders[new_orders] {
        let key = &pool.supplies[&SupplyRef::Planned(order.id)].durable_key;
        // A POQ split can leave an entire lot for the floor without a peg.
        let priority = match pool.planned_order_priority.get(&order.id) {
            Some(&priority) => priority,
            None if order.trigger_type == TriggerType::RopTrigger => (0, DemandRank::Regular),
            None => (0, DemandRank::SafetyStockRefill),
        };
        match order.order_type {
            OrderType::Purchase => {}
            OrderType::Work => {
                components(
                    &mut plan.pending,
                    &mut plan.rows,
                    catalog,
                    routes.source(&order.item_source_id),
                    ComponentParent {
                        durable_key: key,
                        node: &order.node,
                        basis: order.quantity.into(),
                        need_date: order.release_date,
                        priority,
                        demand: DemandRef::PlannedWorkOrder(order.id),
                        enables_supply: Some(EnabledSupply::PlannedOrder(order.id)),
                        phantom_parent: None,
                    },
                )?;
            }
            OrderType::Transfer => {
                if !dependencies
                    .external_sources
                    .contains(&order.item_source_id)
                {
                    plan.rows.reserve(1)?;
                    dispatch(&mut plan.pending, order, key, priority)?;
                }
            }
        }
    }
    Ok(())
}

/// Quantity basis and lineage for one make lot or one phantom requirement.
#[derive(Debug)]
pub(super) struct ComponentParent<'a> {
    pub(super) durable_key: &'a str,
    pub(super) node: &'a PoolNodeKey,
    pub(super) basis: qty::RequirementBasis,
    pub(super) need_date: NaiveDate,
    pub(super) priority: Priority,
    pub(super) demand: DemandRef,
    pub(super) enables_supply: Option<EnabledSupply>,
    pub(super) phantom_parent: Option<ReqId>,
}

/// Expand one BOM level using the selected revision, conversion rates and child pool policies.
pub(super) fn components(
    pending: &mut PendingNodes<'_>,
    rows: &mut PlanRows,
    catalog: &Catalog<'_>,
    source: &ItemSource,
    parent: ComponentParent<'_>,
) -> Result<(), PlanError> {
    let (priority, rank) = parent.priority;
    let site = &parent.node.site_location_id;
    let (Some(revision), Some(stock_rate)) = (&source.bom_revision_id, source.parent_stock_rate)
    else {
        return Err(error::internal_invariant(format!(
            "make source {:?} requires a revision and parent stock rate",
            source.id
        )));
    };
    let lines = &catalog.components[revision];
    rows.reserve(lines.len())?;
    for line in lines {
        let child = catalog.policies[&(&line.component_item_id, site)];
        let pool = if child.pool_isolated {
            &parent.node.demand_pool_id
        } else {
            catalog.common_pool_id
        };
        let basis = qty::component_basis(
            parent.basis,
            line.quantity_per_unit,
            line.comp_rate,
            stock_rate,
            line.scrap_allowance_rate,
        )?;
        enqueue(
            pending,
            DemandOccurrence {
                // Include every phantom level so separate paths to a shared leaf stay distinct.
                durable_key: if line.durable_key.is_empty() {
                    parent.durable_key.to_owned()
                } else {
                    format!("{}\0component:{}", parent.durable_key, line.durable_key)
                },
                demand: parent.demand.clone(),
                node: PoolNodeKey {
                    item_id: line.component_item_id.clone(),
                    site_location_id: site.clone(),
                    demand_pool_id: pool.clone(),
                },
                need_date: parent.need_date,
                quantity: basis.rounded()?,
                fulfilled_qty: Decimal::ZERO,
                priority,
                enables_supply: parent.enables_supply.clone(),
                parent: None,
                bom_operation_line_id: Some(line.bom_operation_line_id.clone()),
            },
            rank,
            parent.phantom_parent,
            basis,
        )?;
    }
    Ok(())
}

fn dispatch(
    pending: &mut PendingNodes<'_>,
    order: &PlannedOrder,
    key: &str,
    (priority, rank): Priority,
) -> Result<(), PlanError> {
    let Some(origin) = &order.src_site_location_id else {
        return Err(error::internal_invariant(format!(
            "planned transfer order {:?} requires an origin site",
            order.id
        )));
    };
    enqueue(
        pending,
        DemandOccurrence {
            durable_key: key.to_owned(),
            demand: DemandRef::PlannedTransferOrder(order.id),
            node: PoolNodeKey {
                site_location_id: origin.clone(),
                ..order.node.clone()
            },
            need_date: order.release_date,
            quantity: order.quantity,
            fulfilled_qty: Decimal::ZERO,
            priority,
            enables_supply: Some(EnabledSupply::PlannedOrder(order.id)),
            parent: None,
            bom_operation_line_id: None,
        },
        rank,
        None,
        order.quantity.into(),
    )
}

fn enqueue(
    pending: &mut PendingNodes<'_>,
    demand: DemandOccurrence,
    rank: DemandRank,
    phantom_parent: Option<ReqId>,
    basis: qty::RequirementBasis,
) -> Result<(), PlanError> {
    let Some(node) = pending.get_mut(&NodeKey {
        item_id: demand.node.item_id.clone(),
        site_location_id: demand.node.site_location_id.clone(),
    }) else {
        return Err(error::internal_invariant(format!(
            "explosion must target a pending child node, got {:?}",
            demand.node
        )));
    };
    node.entry(demand.node.demand_pool_id.clone())
        .or_default()
        .demands
        .push(PendingDemand {
            occurrence: demand,
            rank,
            phantom_parent,
            basis,
        });
    Ok(())
}

#[cfg(test)]
mod tests {
    use rust_decimal::Decimal;

    use crate::{
        DemandRef, EnabledSupply, ExtKey, OrderType, PlanError, PlannedOrderId, PoolNodeKey,
        SupplyRef,
        fixture::{SnapshotBuilder, day},
        net::tests::net,
    };

    fn pump(lead: u32) -> (SnapshotBuilder, PoolNodeKey, PoolNodeKey, ExtKey) {
        let mut b = SnapshotBuilder::default();
        let pump = b.item("pump");
        let motor = b.item("motor");
        let bom = b.bom(&pump);
        let line = b.component(&bom, &motor, 2);
        b.make(&pump, &bom, lead);
        b.buy(&motor, 2);
        (b, pump, motor, line)
    }

    #[test]
    fn work_lot_creates_a_motor_requirement_and_purchase() -> Result<(), PlanError> {
        let (mut b, pump, motor, line) = pump(3);
        b.sale(&pump, 10, 8);
        let result = net(&b.build())?;
        assert_eq!(result.planned_orders.len(), 2);
        let work = &result.planned_orders[0];
        assert_eq!(work.order_type, OrderType::Work);
        assert_eq!(work.node, pump);
        assert_eq!(work.quantity, Decimal::TEN);
        assert_eq!(work.release_date, day(5));

        assert_eq!(result.requirements.len(), 2);
        let child = &result.requirements[1];
        assert_eq!(child.node, motor);
        assert_eq!(child.demand, DemandRef::PlannedWorkOrder(work.id));
        assert_eq!(child.bom_operation_line_id, Some(line));
        assert_eq!(
            child.enables_supply,
            Some(EnabledSupply::PlannedOrder(work.id))
        );
        assert_eq!(child.parent_requirement_id, None);
        assert_eq!(child.required_qty, Decimal::from(20));
        assert_eq!(child.need_date, day(5));

        let purchase = &result.planned_orders[1];
        assert_eq!(purchase.order_type, OrderType::Purchase);
        assert_eq!(purchase.node, motor);
        assert_eq!(purchase.quantity, Decimal::from(20));
        assert_eq!(purchase.release_date, day(3));
        assert_eq!(purchase.available_date, day(5));
        Ok(())
    }

    #[test]
    fn row_06_component_is_needed_at_the_recovered_release() -> Result<(), PlanError> {
        let (mut b, pump, motor, _) = pump(5);
        b.sale(&pump, 1, 2);
        let receipt = b.po(&motor, 2, 3);
        let mut snapshot = b.build();
        snapshot.sources[1].lead_time_days = 4;
        let result = net(&snapshot)?;
        let work = &result.planned_orders[0];
        assert_eq!(work.required_release_date, day(-3));
        assert_eq!(work.release_date, day(0));
        assert_eq!(work.available_date, day(5));
        assert!(work.past_due);
        assert_eq!(result.requirements[1].node, motor);
        assert_eq!(result.requirements[1].need_date, day(0));
        assert_eq!(result.peggings[1].supply, receipt);
        assert_eq!(result.peggings[1].effective_avail_date, Some(day(3)));
        Ok(())
    }

    #[test]
    fn row_03_reused_make_surplus_explodes_one_full_lot() -> Result<(), PlanError> {
        let (mut b, pump, motor, _) = pump(5);
        b.sale(&pump, 4, 1);
        b.sale(&pump, 6, 2);
        let mut snapshot = b.build();
        snapshot.sources[0].min_order_qty = Decimal::TEN;
        let result = net(&snapshot)?;
        assert_eq!(result.planned_orders_for_node(&pump).count(), 1);
        let work = &result.planned_orders[0];
        assert_eq!(work.quantity, Decimal::TEN);
        assert_eq!(result.peggings[0].supply, SupplyRef::Planned(work.id));
        assert_eq!(result.peggings[1].supply, SupplyRef::Planned(work.id));
        assert_eq!(result.requirements.len(), 3);
        let child = &result.requirements[2];
        assert_eq!(child.node, motor);
        assert_eq!(child.required_qty, Decimal::from(20));
        assert_eq!(child.need_date, day(0));
        Ok(())
    }

    #[test]
    fn split_lots_explode_their_own_quantities_including_surplus() -> Result<(), PlanError> {
        let (mut b, pump, motor, _) = pump(2);
        b.sale(&pump, 13, 7);
        let mut snapshot = b.build();
        let source = &mut snapshot.sources[0];
        source.min_order_qty = Decimal::from(6);
        source.max_order_qty = Some(Decimal::TEN);
        source.order_multiple = Some(Decimal::TWO);
        let result = net(&snapshot)?;
        // Round 13 up to 14. Reserve 6 per lot and put the extra 2 on the first.
        assert_eq!(result.planned_orders_for_node(&pump).count(), 2);
        assert_eq!(result.requirements.len(), 3);
        for (i, (lot, motors)) in [(8, 16), (6, 12)].into_iter().enumerate() {
            let order = &result.planned_orders[i];
            assert_eq!(order.quantity, Decimal::from(lot));
            let child = &result.requirements[i + 1];
            assert_eq!(child.node, motor);
            assert_eq!(child.required_qty, Decimal::from(motors));
            assert_eq!(child.demand, DemandRef::PlannedWorkOrder(order.id));
            assert_eq!(
                child.enables_supply,
                Some(EnabledSupply::PlannedOrder(order.id))
            );
        }
        Ok(())
    }

    #[test]
    fn rates_and_scrap_round_only_the_final_component_quantity() -> Result<(), PlanError> {
        let (mut b, pump, _, _) = pump(2);
        b.sale(&pump, 5, 7);
        let mut snapshot = b.build();
        snapshot.sources[0].parent_stock_rate = Some(Decimal::from(3));
        let line = &mut snapshot.boms[0].components[0];
        line.comp_rate = Decimal::new(25, 1);
        line.scrap_allowance_rate = Decimal::new(1, 1);
        let result = net(&snapshot)?;
        // 5 * 2 * 2.5 / 3 * 1.1 rounds to 9.166667. Rounding before scrap gives 9.166666.
        assert_eq!(
            result.requirements[1].required_qty,
            Decimal::new(9_166_667, 6)
        );
        Ok(())
    }

    #[test]
    fn positive_component_that_rounds_to_zero_is_an_error() {
        let (mut b, pump, _, _) = pump(2);
        b.sale(&pump, 1, 7);
        let mut snapshot = b.build();
        snapshot.sources[0].parent_stock_rate = Some(Decimal::from(10));
        snapshot.boms[0].components[0].quantity_per_unit = Decimal::new(1, 6);
        assert!(net(&snapshot).unwrap_err().is_requirement_rounded_to_zero());
    }

    #[test]
    fn isolated_motors_keep_the_project_pool_and_seals_share_stock() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let pump = b.item("pump");
        let motor = b.item("motor");
        let seal = b.item("seal");
        let bom = b.bom(&pump);
        b.component(&bom, &motor, 2);
        b.component(&bom, &seal, 1);
        b.make(&pump, &bom, 2);
        b.buy(&motor, 1);
        b.buy(&seal, 1);
        let project = ExtKey("project".into());
        let project_pump = PoolNodeKey {
            demand_pool_id: project.clone(),
            ..pump.clone()
        };
        let project_motor = PoolNodeKey {
            demand_pool_id: project,
            ..motor.clone()
        };
        b.sale(&project_pump, 2, 6);
        b.sale(&pump, 1, 6);
        b.free_stock(&motor, 6);
        b.free_stock(&seal, 3);
        let mut snapshot = b.build();
        snapshot.policies[1].pool_isolated = true;
        let result = net(&snapshot)?;

        assert_eq!(result.planned_orders_for_node(&motor).count(), 0);
        assert_eq!(result.planned_orders_for_node(&project_motor).count(), 1);
        assert_eq!(result.planned_orders[2].node, project_motor);
        assert_eq!(result.planned_orders[2].quantity, Decimal::from(4));
        let seals: Vec<_> = result
            .requirements
            .iter()
            .filter(|r| r.node == seal)
            .map(|r| r.required_qty)
            .collect();
        assert_eq!(seals, [Decimal::ONE, Decimal::TWO]);
        assert_eq!(result.planned_orders_for_item(&seal.item_id).count(), 0);
        Ok(())
    }

    fn transfer() -> (SnapshotBuilder, PoolNodeKey, PoolNodeKey) {
        let mut b = SnapshotBuilder::default();
        let site = b.site(&ExtKey("daily".into()));
        let mut destination = b.item("part");
        let mut origin = b.item_at("part", &site);
        destination.demand_pool_id = ExtKey("project".into());
        origin.demand_pool_id = destination.demand_pool_id.clone();
        b.transfer(&destination, &site, 3);
        b.buy(&origin, 2);
        (b, destination, origin)
    }

    #[test]
    fn transfer_dispatches_the_full_lot_from_the_same_pool() -> Result<(), PlanError> {
        let (mut b, destination, origin) = transfer();
        b.sale(&destination, 4, 9);
        let mut snapshot = b.build();
        snapshot.sources[0].min_order_qty = Decimal::TEN;
        let result = net(&snapshot)?;
        assert_eq!(result.planned_orders.len(), 2);
        let transfer = &result.planned_orders[0];
        assert_eq!(transfer.order_type, OrderType::Transfer);
        assert_eq!(transfer.quantity, Decimal::TEN);
        assert_eq!(transfer.release_date, day(6));
        assert_eq!(result.requirements.len(), 2);
        let dispatch = &result.requirements[1];
        assert_eq!(dispatch.node, origin);
        assert_eq!(dispatch.need_date, day(6));
        assert_eq!(dispatch.required_qty, Decimal::TEN);
        assert_eq!(
            dispatch.demand,
            DemandRef::PlannedTransferOrder(transfer.id)
        );
        assert_eq!(
            dispatch.enables_supply,
            Some(EnabledSupply::PlannedOrder(transfer.id))
        );
        assert_eq!(dispatch.bom_operation_line_id, None);
        assert_eq!(dispatch.parent_requirement_id, None);
        let purchase = &result.planned_orders[1];
        assert_eq!(purchase.node, origin);
        assert_eq!(purchase.order_type, OrderType::Purchase);
        assert_eq!(purchase.quantity, Decimal::TEN);
        assert_eq!(purchase.release_date, day(4));
        assert_eq!(purchase.available_date, day(6));
        Ok(())
    }

    #[test]
    fn dispatch_inherits_priority_over_a_same_day_sale_at_the_origin() -> Result<(), PlanError> {
        let (mut b, destination, origin) = transfer();
        b.sale(&destination, 4, 9);
        let local = b.sale(&origin, 1, 6);
        let stock = b.free_stock(&origin, 4);
        let mut snapshot = b.build();
        snapshot.demands[0].priority = -1;
        let result = net(&snapshot)?;
        let dispatch = &result.requirements[1];
        assert_eq!(
            dispatch.demand,
            DemandRef::PlannedTransferOrder(PlannedOrderId(1))
        );
        assert_eq!(result.requirements[2].demand, local);
        assert_eq!(result.peggings[1].requirement_id, dispatch.id);
        assert_eq!(result.peggings[1].supply, stock);
        assert_eq!(result.peggings[1].pegged_qty, Decimal::from(4));
        Ok(())
    }

    #[test]
    fn only_a_scoped_run_omits_the_cross_subsidiary_dispatch() -> Result<(), PlanError> {
        let (mut b, destination, origin) = transfer();
        b.sale(&destination, 4, 9);
        let mut snapshot = b.build();
        snapshot.sites[1].subsidiary_id = ExtKey("foreign".into());
        let scoped = net(&snapshot)?;
        assert_eq!(scoped.requirements.len(), 1);
        assert_eq!(scoped.planned_orders.len(), 1);
        assert!(scoped.planned_orders[0].intercompany);

        snapshot.scope_subsidiary_id = None;
        let consolidated = net(&snapshot)?;
        assert_eq!(consolidated.requirements.len(), 2);
        assert_eq!(consolidated.requirements[1].node, origin);
        Ok(())
    }

    #[test]
    fn existing_work_order_uses_only_snapshot_inputs() -> Result<(), PlanError> {
        let (mut b, pump, motor, _) = pump(3);
        let job = b.work_order(&pump, 10, 1, 4, Some(3));
        b.sale(&pump, 10, 4);
        let input = b.work_order_input(&job, &motor, 7, 2);
        let stock = b.free_stock(&motor, 3);
        let result = net(&b.build())?;
        assert_eq!(result.requirements.len(), 2);
        let child = &result.requirements[1];
        assert_eq!(child.demand, input);
        assert_eq!(child.need_date, day(2));
        assert_eq!(child.required_qty, Decimal::from(7));
        assert_eq!(result.peggings[0].supply, job);
        assert_eq!(result.peggings[1].supply, stock);
        assert_eq!(result.peggings[1].requirement_id, child.id);
        assert_eq!(result.planned_orders.len(), 1);
        assert_eq!(result.planned_orders[0].node, motor);
        assert_eq!(result.planned_orders[0].quantity, Decimal::from(4));
        Ok(())
    }

    #[test]
    fn firmed_work_uses_frozen_lines_instead_of_the_current_bom() -> Result<(), PlanError> {
        let (mut b, pump, motor, _) = pump(3);
        let firm_planned_order = b.firm_planned_order(&pump, 10, 4, OrderType::Work);
        b.sale(&pump, 10, 4);
        let frozen = b.firm_planned_order_line(&firm_planned_order, &motor, 12, 2);
        let result = net(&b.build())?;
        assert_eq!(result.requirements.len(), 2);
        assert_eq!(result.requirements[1].demand, frozen);
        assert_eq!(result.planned_orders.len(), 1);
        assert_eq!(result.planned_orders[0].node, motor);
        assert_eq!(result.planned_orders[0].quantity, Decimal::from(12));
        Ok(())
    }

    #[test]
    fn existing_transfer_uses_only_the_snapshot_dispatch() -> Result<(), PlanError> {
        let (mut b, destination, origin) = transfer();
        let (_, dispatch) =
            b.transfer_awaiting_dispatch("line", &destination, &origin.site_location_id, 5, 3, 6);
        b.sale(&destination, 5, 6);
        let result = net(&b.build())?;
        assert_eq!(result.requirements.len(), 2);
        assert_eq!(result.requirements[1].demand, dispatch);
        assert_eq!(result.planned_orders.len(), 1);
        assert_eq!(result.planned_orders[0].node, origin);
        assert_eq!(result.planned_orders[0].quantity, Decimal::from(5));
        Ok(())
    }

    #[test]
    fn three_levels_schedule_each_child_from_its_immediate_parent() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let pump = b.item("pump");
        let motor = b.item("motor");
        let bearing = b.item("bearing");
        let pump_bom = b.bom(&pump);
        let motor_bom = b.bom(&motor);
        b.component(&pump_bom, &motor, 2);
        b.component(&motor_bom, &bearing, 3);
        b.make(&pump, &pump_bom, 2);
        b.make(&motor, &motor_bom, 3);
        b.buy(&bearing, 1);
        b.sale(&pump, 5, 10);
        let result = net(&b.build())?;
        assert_eq!(result.planned_orders.len(), 3);
        assert_eq!(result.requirements.len(), 3);
        for (i, (node, quantity, need, release)) in
            [(pump, 5, 10, 8), (motor, 10, 8, 5), (bearing, 30, 5, 4)]
                .into_iter()
                .enumerate()
        {
            let req = &result.requirements[i];
            let order = &result.planned_orders[i];
            assert_eq!(req.node, node);
            assert_eq!(req.required_qty, Decimal::from(quantity));
            assert_eq!(req.need_date, day(need));
            assert_eq!(order.node, node);
            assert_eq!(order.quantity, Decimal::from(quantity));
            assert_eq!(order.release_date, day(release));
            assert_eq!(order.available_date, day(need));
        }
        Ok(())
    }

    #[test]
    fn shared_child_sorts_both_parents_and_direct_needs_by_priority() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let first = b.item("first");
        let second = b.item("second");
        let child = b.item("bolt");
        let a = b.bom(&first);
        let b_revision = b.bom(&second);
        let line_one = b.component(&a, &child, 1);
        let line_two = b.component(&a, &child, 2);
        b.component(&b_revision, &child, 1);
        b.make(&first, &a, 2);
        b.make(&second, &b_revision, 1);
        b.buy(&child, 1);
        b.sale(&first, 4, 8);
        b.sale(&second, 6, 7);
        let direct = b.sale(&child, 1, 6);
        let free = b.free_stock(&child, 6);
        let mut snapshot = b.build();
        snapshot.demands[0].priority = 5;
        snapshot.demands[1].priority = -1;

        // Both parents release on Day 6. The second parent's demand wins the stock.
        let result = net(&snapshot)?;
        assert_eq!(result.requirements.len(), 6);
        let needs = &result.requirements[2..];
        assert!(
            needs
                .iter()
                .all(|r| r.node == child && r.need_date == day(6))
        );
        assert_eq!(
            needs[0].demand,
            DemandRef::PlannedWorkOrder(PlannedOrderId(2))
        );
        assert_eq!(needs[1].demand, direct);
        assert_eq!(
            needs[2].demand,
            DemandRef::PlannedWorkOrder(PlannedOrderId(1))
        );
        assert_eq!(needs[2].bom_operation_line_id, Some(line_one));
        assert_eq!(needs[3].bom_operation_line_id, Some(line_two));
        assert_eq!(result.peggings[2].requirement_id, needs[0].id);
        assert_eq!(result.peggings[2].supply, free);
        assert_eq!(result.peggings[2].pegged_qty, Decimal::from(6));

        snapshot.boms[0].components.reverse();
        snapshot.boms.reverse();
        snapshot.policies.reverse();
        snapshot.sources.reverse();
        snapshot.demands.reverse();
        assert_eq!(net(&snapshot)?, result);
        Ok(())
    }
}

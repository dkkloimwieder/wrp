//! Integration tests for the shared planning fixtures.

use chrono::{Datelike, Weekday};
use mrp_core::{
    ActionMessage, ActionTarget, ActionType, DemandRef, EnabledSupply, ExtKey, OrderType, Pegging,
    PeggingType, PlannedOrder, PlannedOrderId, PlanningResult, ReqId, Requirement, SourceType,
    SupplyRef, SupplyType, TriggerType,
    fixture::{SnapshotBuilder, day, normalize},
};
use rust_decimal::Decimal;

#[test]
fn default_snapshot_uses_calendar_days_across_weekends() {
    let snapshot = SnapshotBuilder::default().build();
    assert_eq!(snapshot.snapshot_date, day(0));
    assert_eq!(day(0).weekday(), Weekday::Mon);
    assert_eq!(day(-1).to_string(), "2026-01-04");
    assert_eq!(day(6).weekday(), Weekday::Sun);
    assert_eq!(snapshot.common_pool_id.0, "common");
    assert_eq!(snapshot.sites.len(), 1);
    assert_eq!(snapshot.calendars.len(), 1);
    let site = &snapshot.sites[0];
    let calendar = &snapshot.calendars[0];
    assert_eq!(
        snapshot.scope_subsidiary_id.as_ref(),
        Some(&site.subsidiary_id)
    );
    assert_eq!(site.calendar_id, calendar.id);
    assert_eq!(calendar.workday_mask, 127);
    assert!(calendar.exceptions.is_empty());
}

#[test]
fn two_level_bom_links_assembly_to_motor_to_coil() {
    let mut f = SnapshotBuilder::default();
    let assembly = f.item("assembly");
    let motor = f.item("motor");
    let coil = f.item("coil");
    let top = f.bom(&assembly);
    let motor_line = f.component(&top, &motor, 2);
    let sub = f.bom(&motor);
    let coil_line = f.component(&sub, &coil, Decimal::new(125, 2));
    let assembly_route = f.make(&assembly, &top, 3);
    let motor_route = f.make(&motor, &sub, 2);
    let coil_route = f.buy(&coil, 1);
    let sale = f.sale(&assembly, 10, 6);

    let snapshot = f.build();
    assert_eq!(snapshot.demands[0].demand, sale);
    assert_eq!(snapshot.demands[0].node, assembly);
    assert_eq!(snapshot.policies.len(), 3);
    assert_eq!(snapshot.boms.len(), 2);
    for (route, parent, line, child, ratio) in [
        (assembly_route, assembly, motor_line, &motor, Decimal::TWO),
        (
            motor_route,
            motor.clone(),
            coil_line,
            &coil,
            Decimal::new(125, 2),
        ),
    ] {
        let source = snapshot.sources.iter().find(|s| s.id == route);
        let Some(source) = source else {
            unreachable!("missing route for {parent:?}")
        };
        assert_eq!(source.item_id, parent.item_id);
        assert_eq!(source.source_type, SourceType::Make);
        assert_eq!(source.parent_stock_rate, Some(Decimal::ONE));
        let revision = snapshot
            .boms
            .iter()
            .find(|b| Some(&b.id) == source.bom_revision_id.as_ref());
        let Some(revision) = revision else {
            unreachable!("missing revision for {route:?}")
        };
        assert_eq!(Some(&revision.bom_id), source.bom_id.as_ref());
        assert_eq!(revision.site_location_id, parent.site_location_id);
        assert_eq!(revision.components.len(), 1);
        let component = &revision.components[0];
        assert_eq!(component.bom_operation_line_id, line);
        assert_eq!(component.component_item_id, child.item_id);
        assert_eq!(component.quantity_per_unit, ratio);
    }
    let buy = &snapshot.sources[2];
    assert_eq!(buy.id, coil_route);
    assert_eq!(buy.item_id, coil.item_id);
    assert!(buy.vendor_id.is_some());
}

#[test]
fn reservations_keep_nettable_and_blocked_stock_separate() {
    let mut f = SnapshotBuilder::default();
    let node = f.item("bolt");
    f.free_stock(&node, 3);
    let locked = f.hard_inventory(&node, 2);
    let blocked = f.blocked_inventory(&node, 4);
    let free = f.free_stock(&node, 1);
    let sale = f.sales_release(&node, 10, 1);
    let allocation = f.hard_allocation(&locked, &sale, 2);
    f.hard_allocation(&blocked, &sale, 4);
    let snapshot = f.build();

    assert_eq!(free, SupplyRef::AggregatedInventory(node));
    assert_eq!(snapshot.opening_stock.len(), 1);
    let stock = &snapshot.opening_stock[0];
    assert_eq!(stock.free_qty, Decimal::from(4));
    let SupplyRef::HardInventory { inventory_id } = &locked else {
        unreachable!("expected inventory")
    };
    assert_eq!(stock.hard_inventory[inventory_id], Decimal::TWO);
    assert_eq!(stock.hard_inventory.len(), 1);
    let inspection = &snapshot.blocked_inventory[0];
    assert_eq!(inspection.quantity, Decimal::from(4));
    assert_eq!(
        blocked,
        SupplyRef::HardInventory {
            inventory_id: inspection.inventory_id.clone()
        }
    );
    assert_eq!(snapshot.hard_allocations[0].allocation_line_id, allocation);
    assert_eq!(snapshot.hard_allocations[0].supply, locked);
    assert_eq!(snapshot.hard_allocations[1].supply, blocked);
    assert_eq!(snapshot.hard_allocations[1].demand, sale);
    assert!(matches!(sale, DemandRef::SalesOrderLineRelease(_)));
}

#[test]
fn only_the_undispatched_leg_needs_origin_stock() {
    let mut f = SnapshotBuilder::default();
    let origin = f.item("pump");
    let weekdays = f.calendar(31);
    let site = f.site(&weekdays);
    let dest = f.item_at("pump", &site);
    let src = &origin.site_location_id;
    f.transfer(&dest, src, 3);
    let transit = f.transfer_in_transit("line", &dest, src, 35, 3);
    let (waiting, dispatch) = f.transfer_awaiting_dispatch("line", &dest, src, 40, 2, 5);
    let snapshot = f.build();

    assert_eq!(snapshot.sites[1].calendar_id, weekdays);
    assert_eq!(snapshot.calendars[1].workday_mask, 31);
    assert_eq!(snapshot.sources[0].src_site_location_id.as_ref(), Some(src));
    assert_eq!(snapshot.sources[0].site_location_id, site);
    assert_eq!(snapshot.supplies[0].id, snapshot.supplies[1].id);
    assert_ne!(transit, waiting);
    assert_eq!(
        snapshot.supplies[0].supply_type,
        SupplyType::TransferInTransit
    );
    assert_eq!(
        snapshot.supplies[1].supply_type,
        SupplyType::TransferAwaitingDispatch
    );
    assert_eq!(snapshot.demands.len(), 1);
    let demand = &snapshot.demands[0];
    assert_eq!(demand.demand, dispatch);
    assert_eq!(demand.node, origin);
    assert_eq!(demand.quantity, Decimal::from(40));
    assert_eq!(demand.need_date, day(2));
    assert_eq!(
        demand.enables_supply,
        Some(EnabledSupply::TransferAwaitingDispatch(
            snapshot.supplies[1].id.clone()
        ))
    );
}

#[test]
fn row_12_one_reservation_spans_both_transfer_legs() {
    let mut f = SnapshotBuilder::default();
    let origin = f.item("pump").site_location_id;
    let calendar = f.calendar(127);
    let site = f.site(&calendar);
    let dest = f.item_at("pump", &site);
    let transit = f.transfer_in_transit("line", &dest, &origin, 35, 3);
    let (waiting, _) = f.transfer_awaiting_dispatch("line", &dest, &origin, 40, 2, 5);
    let sale = f.sale(&dest, 50, 5);
    let line = f.hard_allocation(&transit, &sale, 35);
    let portion = f.hard_allocation_portion(&line, &waiting, &sale, 15);
    assert_eq!(portion, line);

    let portions = f.build().hard_allocations;
    assert_eq!(portions.len(), 2);
    for (row, supply, qty) in [(&portions[0], transit, 35), (&portions[1], waiting, 15)] {
        assert_eq!(row.allocation_line_id, line);
        assert_eq!(row.demand, sale);
        assert_eq!(row.supply, supply);
        assert_eq!(row.open_qty, Decimal::from(qty));
    }
}

#[test]
fn remaining_work_days_are_independent_of_the_receipt_date() {
    let mut f = SnapshotBuilder::default();
    let weekdays = f.calendar(31);
    let site = f.site(&weekdays);
    let node = f.item_at("pump", &site);
    // Friday to Monday spans three calendar days but only one working day.
    f.work_order(&node, 1, 4, 7, Some(1));
    f.work_order(&node, 1, 4, 7, None);
    let jobs = f.build().supplies;
    assert_eq!(jobs[0].fixed_receipt_date, Some(day(7)));
    assert_eq!(jobs[0].remaining_run_days, Some(1));
    assert_eq!(jobs[1].remaining_run_days, None);
}

#[test]
fn existing_receipts_keep_their_own_inputs_and_dates() {
    let mut f = SnapshotBuilder::default();
    let pump = f.item("pump");
    let motor = f.item("motor");
    let job = f.work_order(&pump, 7, 0, 5, Some(5));
    let input = f.work_order_input(&job, &motor, 14, 1);
    let firm = f.firm_planned_order(&pump, 1, 8, OrderType::Work);
    let frozen = f.firm_planned_order_line(&firm, &motor, 2, 3);
    f.po(&motor, 4, -1);
    f.po_release(&motor, 10, 1);
    let forecast = f.forecast(&pump, 8, 9);
    let snapshot = f.build();

    let receipts = &snapshot.supplies;
    assert_eq!(receipts[0].remaining_run_days, Some(5));
    assert_eq!(receipts[1].firm_planned_order_type, Some(OrderType::Work));
    assert_eq!(receipts[2].supply_type, SupplyType::PurchaseOrderLine);
    assert_eq!(receipts[2].fixed_receipt_date, Some(day(-1)));
    assert_eq!(receipts[2].available_date, None);
    assert_eq!(
        receipts[3].supply_type,
        SupplyType::PurchaseOrderLineRelease
    );
    assert_eq!(receipts[3].available_date, Some(day(1)));
    let demands = &snapshot.demands;
    assert_eq!(demands[0].demand, input);
    assert_eq!(demands[0].need_date, day(1));
    assert_eq!(
        demands[0].enables_supply,
        Some(EnabledSupply::WorkOrder(receipts[0].id.clone()))
    );
    assert_eq!(demands[1].demand, frozen);
    assert_eq!(
        demands[1].enables_supply,
        Some(EnabledSupply::FirmPlannedOrder(receipts[1].id.clone()))
    );
    assert_eq!(demands[2].demand, forecast);
    assert_eq!(demands[2].enables_supply, None);
}

// A sales line needs a pump made from a motor. The motor arrives late.
fn result([sale, input]: [ReqId; 2], [job, purchase]: [PlannedOrderId; 2]) -> PlanningResult {
    let mut f = SnapshotBuilder::default();
    let pump = f.item("pump");
    let motor = f.item("motor");
    let work = PlannedOrder {
        mrp_start_date: None,
        mrp_due_date: None,
        id: job,
        node: pump.clone(),
        item_source_id: ExtKey("assembly".into()),
        order_type: OrderType::Work,
        intercompany: false,
        vendor_id: None,
        src_site_location_id: None,
        bom_id: Some(ExtKey("kit".into())),
        bom_revision_id: Some(ExtKey("revision".into())),
        split_index: 1,
        quantity: Decimal::ONE,
        start_qty: Decimal::ONE,
        required_release_date: day(1),
        release_date: day(1),
        receipt_date: day(3),
        available_date: day(3),
        projected_available_date: Some(day(4)),
        past_due: false,
        trigger_type: TriggerType::MrpShortage,
    };
    let buy = PlannedOrder {
        id: purchase,
        node: motor.clone(),
        item_source_id: ExtKey("buy".into()),
        order_type: OrderType::Purchase,
        vendor_id: Some(ExtKey("vendor".into())),
        bom_id: None,
        bom_revision_id: None,
        required_release_date: day(-1),
        release_date: day(0),
        receipt_date: day(2),
        available_date: day(2),
        projected_available_date: Some(day(2)),
        past_due: true,
        ..work.clone()
    };
    let customer = Requirement {
        id: sale,
        node: pump,
        demand: DemandRef::SalesOrderLine(ExtKey("sale".into())),
        bom_operation_line_id: None,
        enables_supply: None,
        parent_requirement_id: None,
        need_date: day(3),
        required_qty: Decimal::ONE,
        covered_on_time_qty: Decimal::ZERO,
        covered_late_qty: Decimal::ONE,
        uncovered_qty: Decimal::ZERO,
        projected_coverage_date: Some(day(4)),
        at_risk: true,
    };
    let component = Requirement {
        id: input,
        node: motor.clone(),
        demand: DemandRef::PlannedWorkOrder(job),
        bom_operation_line_id: Some(ExtKey("line".into())),
        enables_supply: Some(EnabledSupply::PlannedOrder(job)),
        parent_requirement_id: Some(sale),
        need_date: day(1),
        projected_coverage_date: Some(day(2)),
        ..customer.clone()
    };
    let peg = Pegging {
        requirement_id: sale,
        pegging_type: PeggingType::Soft,
        allocation_line_id: None,
        supply: SupplyRef::Planned(job),
        effective_avail_date: Some(day(4)),
        supply_uncertain: false,
        pegged_qty: Decimal::ONE,
        late: true,
    };
    let input_peg = Pegging {
        requirement_id: input,
        supply: SupplyRef::Planned(purchase),
        effective_avail_date: Some(day(2)),
        ..peg.clone()
    };
    let late = ActionMessage {
        node: motor,
        target: ActionTarget::Requirement(input),
        action_type: ActionType::LateComponent,
        scheduled_date: Some(day(1)),
        suggested_date: None,
        scheduled_qty: Some(Decimal::ONE),
        suggested_qty: None,
        reason: "Motor arrives late".into(),
    };
    let release = ActionMessage {
        target: ActionTarget::PlannedOrder(purchase),
        action_type: ActionType::PastDueRelease,
        scheduled_date: Some(day(-1)),
        reason: "Required release precedes Day 0".into(),
        ..late.clone()
    };
    PlanningResult {
        planned_order_loads: Vec::new(),
        capacity_loads: Vec::new(),
        planned_orders: vec![work, buy],
        requirements: vec![customer, component],
        peggings: vec![peg, input_peg],
        actions: vec![late, release],
    }
}

#[test]
fn result_queries_select_only_matching_rows() {
    let result = result([ReqId(1), ReqId(2)], [PlannedOrderId(3), PlannedOrderId(4)]);
    let demand = DemandRef::PlannedWorkOrder(PlannedOrderId(3));
    let Some(input) = result.requirement(&demand) else {
        unreachable!("missing component")
    };
    assert_eq!(input.id, ReqId(2));
    assert_eq!(
        result.requirement(&DemandRef::Forecast(ExtKey("unused".into()))),
        None
    );
    assert_eq!(
        result.pegs(input.id).collect::<Vec<_>>(),
        [&result.peggings[1]]
    );
    assert_eq!(
        result
            .planned_orders_for_node(&input.node)
            .collect::<Vec<_>>(),
        [&result.planned_orders[1]]
    );
    assert_eq!(
        result
            .actions_by_type(ActionType::PastDueRelease)
            .collect::<Vec<_>>(),
        [&result.actions[1]]
    );
}

#[test]
fn component_lookup_does_not_choose_a_sibling_by_position() {
    let mut plan = result([ReqId(1), ReqId(2)], [PlannedOrderId(3), PlannedOrderId(4)]);
    let demand = DemandRef::PlannedWorkOrder(PlannedOrderId(3));
    let second = ExtKey("second-line".into());
    plan.requirements.push(Requirement {
        id: ReqId(5),
        bom_operation_line_id: Some(second.clone()),
        ..plan.requirements[1].clone()
    });
    for _ in 0..2 {
        assert_eq!(plan.requirement(&demand), None);
        assert_eq!(plan.requirements_for_demand(&demand).count(), 2);
        let component = plan
            .requirements_for_demand(&demand)
            .find(|r| r.bom_operation_line_id.as_ref() == Some(&second));
        assert_eq!(component.map(|r| r.id), Some(ReqId(5)));
        plan.requirements.reverse();
    }
}

#[test]
fn item_query_includes_other_sites_and_pools_while_node_query_stays_local() {
    let mut plan = result([ReqId(1), ReqId(2)], [PlannedOrderId(3), PlannedOrderId(4)]);
    let local = plan.planned_orders[1].node.clone();
    let mut remote = plan.planned_orders[1].clone();
    remote.id = PlannedOrderId(5);
    remote.node.site_location_id = ExtKey("remote".into());
    remote.node.demand_pool_id = ExtKey("project".into());
    plan.planned_orders.push(remote);
    assert_eq!(
        plan.planned_orders_for_node(&local)
            .map(|p| p.id)
            .collect::<Vec<_>>(),
        [PlannedOrderId(4)]
    );
    assert_eq!(
        plan.planned_orders_for_item(&local.item_id)
            .map(|p| p.id)
            .collect::<Vec<_>>(),
        [PlannedOrderId(4), PlannedOrderId(5)]
    );
}

#[test]
fn normalization_ignores_vector_order_and_local_ids() {
    let mut original = result([ReqId(1), ReqId(2)], [PlannedOrderId(3), PlannedOrderId(4)]);
    let expected = normalize(&original);
    original.planned_orders.reverse();
    original.requirements.reverse();
    original.peggings.reverse();
    original.actions.reverse();
    assert_eq!(normalize(&original), expected);

    let renumbered = result(
        [ReqId(88), ReqId(15)],
        [PlannedOrderId(67), PlannedOrderId(20)],
    );
    assert_eq!(normalize(&renumbered), expected);
}

#[test]
fn normalization_preserves_references_business_values_and_multiplicity() {
    let original = result([ReqId(1), ReqId(2)], [PlannedOrderId(3), PlannedOrderId(4)]);
    let expected = normalize(&original);
    let mut changed = original.clone();
    changed.peggings[0].requirement_id = ReqId(2);
    assert_ne!(normalize(&changed), expected);
    changed = original.clone();
    changed.requirements[1].parent_requirement_id = None;
    assert_ne!(normalize(&changed), expected);
    changed = original.clone();
    changed.planned_orders[0].projected_available_date = None;
    assert_ne!(normalize(&changed), expected);
    changed = original.clone();
    changed.actions[1].target = ActionTarget::PlannedOrder(PlannedOrderId(3));
    assert_ne!(normalize(&changed), expected);
    changed = original.clone();
    changed.peggings.push(original.peggings[0].clone());
    assert_ne!(normalize(&changed), expected);
}

// Two identical work orders each supply one customer and consume one motor.
fn identical_jobs([first, second]: [PlannedOrderId; 2]) -> PlanningResult {
    let mut plan = result([ReqId(1), ReqId(2)], [first, PlannedOrderId(4)]);
    plan.planned_orders.push(PlannedOrder {
        id: second,
        ..plan.planned_orders[0].clone()
    });
    plan.planned_orders[1].quantity = Decimal::TWO;
    plan.requirements.push(Requirement {
        id: ReqId(3),
        demand: DemandRef::SalesOrderLine(ExtKey("other-sale".into())),
        ..plan.requirements[0].clone()
    });
    plan.requirements.push(Requirement {
        id: ReqId(4),
        demand: DemandRef::PlannedWorkOrder(second),
        enables_supply: Some(EnabledSupply::PlannedOrder(second)),
        parent_requirement_id: Some(ReqId(3)),
        ..plan.requirements[1].clone()
    });
    plan.peggings.push(Pegging {
        requirement_id: ReqId(3),
        supply: SupplyRef::Planned(second),
        ..plan.peggings[0].clone()
    });
    plan.peggings.push(Pegging {
        requirement_id: ReqId(4),
        ..plan.peggings[1].clone()
    });
    plan.actions.clear();
    plan
}

#[test]
fn identical_planned_orders_keep_their_own_pegs_and_components() {
    let original = identical_jobs([PlannedOrderId(3), PlannedOrderId(5)]);
    let expected = normalize(&original);
    let mut reordered = identical_jobs([PlannedOrderId(90), PlannedOrderId(10)]);
    reordered.planned_orders.reverse();
    reordered.requirements.reverse();
    reordered.peggings.reverse();
    assert_eq!(normalize(&reordered), expected);

    let mut combined = original.clone();
    combined.peggings[2].supply = SupplyRef::Planned(PlannedOrderId(3));
    assert_ne!(normalize(&combined), expected);

    let mut crossed = original;
    crossed.requirements[1].demand = DemandRef::PlannedWorkOrder(PlannedOrderId(5));
    crossed.requirements[1].enables_supply = Some(EnabledSupply::PlannedOrder(PlannedOrderId(5)));
    crossed.requirements[3].demand = DemandRef::PlannedWorkOrder(PlannedOrderId(3));
    crossed.requirements[3].enables_supply = Some(EnabledSupply::PlannedOrder(PlannedOrderId(3)));
    assert_ne!(normalize(&crossed), expected);
}

#[test]
fn identical_jobs_and_identical_purchases_are_numbered_together() {
    let mut plan = identical_jobs([PlannedOrderId(3), PlannedOrderId(5)]);
    // Both jobs serve the same sale and use separate but identical purchases.
    plan.requirements[0].required_qty = Decimal::TWO;
    plan.requirements[0].covered_late_qty = Decimal::TWO;
    plan.requirements[3].parent_requirement_id = Some(ReqId(1));
    plan.requirements.remove(2);
    plan.peggings[2].requirement_id = ReqId(1);
    plan.planned_orders[1].quantity = Decimal::ONE;
    plan.planned_orders.push(PlannedOrder {
        id: PlannedOrderId(6),
        ..plan.planned_orders[1].clone()
    });
    plan.peggings[3].supply = SupplyRef::Planned(PlannedOrderId(6));
    let expected = normalize(&plan);

    // The two purchases are interchangeable. A shared purchase is different.
    plan.peggings[3].supply = SupplyRef::Planned(PlannedOrderId(4));
    assert_ne!(normalize(&plan), expected);
    plan.peggings[1].supply = SupplyRef::Planned(PlannedOrderId(6));
    assert_eq!(normalize(&plan), expected);
}

//! End-to-end planning through the public snapshot and result types.

use mrp_core::{
    ActionTarget, ActionType, DemandRef, EnabledSupply, ExtKey, LotSizingRule, NodeKey, OrderType,
    PeggingType, PlanError, PlannedOrderId, PlanningMethod, PlanningSnapshot, PoolNodeKey, ReqId,
    SafetyStockPolicy, SupplyRef, TriggerType,
    fixture::{SnapshotBuilder, day},
    plan,
};
use rust_decimal::Decimal;

/// Both sites work every day. Three pumps need six motors and nine seals.
/// Each motor uses four rotors shipped from the second site.
fn pumps(need: i32) -> (PlanningSnapshot, [PoolNodeKey; 5]) {
    let mut b = SnapshotBuilder::default();
    let daily = b.calendar(127);
    let origin = b.site(&daily);
    let pump = b.item("pump");
    let motor = b.item("motor");
    let seal = b.item("seal");
    let rotor = b.item("rotor");
    let source = b.item_at("rotor", &origin);

    let assembly = b.bom(&pump);
    b.component(&assembly, &motor, 2);
    b.component(&assembly, &seal, 3);
    b.make(&pump, &assembly, 2);
    b.buy(&seal, 1);
    let winding = b.bom(&motor);
    b.component(&winding, &rotor, 4);
    b.make(&motor, &winding, 3);
    b.transfer(&rotor, &origin, 2);
    b.buy(&source, 4);
    b.sale(&pump, 3, need);

    // Each newly ready rotor node sorts before the seal.
    (b.build(), [pump, motor, rotor, source, seal])
}

#[test]
fn feasible_two_site_plan_covers_every_level_without_actions() -> Result<(), PlanError> {
    let (snapshot, nodes) = pumps(15);
    let result = plan(&snapshot)?;
    assert!(result.actions.is_empty());
    assert_eq!(result.planned_orders.len(), 5);
    assert_eq!(result.requirements.len(), 5);
    assert_eq!(result.peggings.len(), 5);

    // Work back from Day 15 through assembly, motors, transit and procurement.
    // The seals are needed at assembly start. Goods processing takes zero days.
    let expected = [
        (
            1,
            OrderType::Work,
            3,
            13,
            15,
            snapshot.demands[0].demand.clone(),
        ),
        (
            2,
            OrderType::Work,
            6,
            10,
            13,
            DemandRef::PlannedWorkOrder(PlannedOrderId(1)),
        ),
        (
            3,
            OrderType::Transfer,
            24,
            8,
            10,
            DemandRef::PlannedWorkOrder(PlannedOrderId(2)),
        ),
        (
            4,
            OrderType::Purchase,
            24,
            4,
            8,
            DemandRef::PlannedTransferOrder(PlannedOrderId(3)),
        ),
        (
            5,
            OrderType::Purchase,
            9,
            12,
            13,
            DemandRef::PlannedWorkOrder(PlannedOrderId(1)),
        ),
    ];
    for (i, (id, order_type, quantity, start, finish, demand)) in expected.into_iter().enumerate() {
        let order = &result.planned_orders[i];
        assert_eq!(order.id, PlannedOrderId(id));
        assert_eq!(order.node, nodes[i]);
        assert_eq!(order.order_type, order_type);
        assert_eq!(order.quantity, Decimal::from(quantity));
        assert_eq!(order.required_release_date, day(start));
        assert_eq!(order.release_date, day(start));
        assert_eq!(order.receipt_date, day(finish));
        assert_eq!(order.available_date, day(finish));
        assert_eq!(order.projected_available_date, Some(day(finish)));
        assert!(!order.past_due);

        let row = &result.requirements[i];
        assert_eq!(row.id, ReqId(id));
        assert_eq!(row.node, nodes[i]);
        assert_eq!(row.demand, demand);
        let parent = match demand {
            DemandRef::PlannedWorkOrder(parent) | DemandRef::PlannedTransferOrder(parent) => {
                Some(EnabledSupply::PlannedOrder(parent))
            }
            DemandRef::SalesOrderLine(_) => None,
            _ => unreachable!("unexpected demand in pump fixture"),
        };
        assert_eq!(row.enables_supply, parent);
        assert_eq!(row.need_date, day(finish));
        assert_eq!(row.required_qty, Decimal::from(quantity));
        assert_eq!(row.covered_on_time_qty, Decimal::from(quantity));
        assert_eq!(row.covered_late_qty, Decimal::ZERO);
        assert_eq!(row.uncovered_qty, Decimal::ZERO);
        assert_eq!(row.projected_coverage_date, Some(day(finish)));
        assert!(!row.at_risk);

        let peg = &result.peggings[i];
        assert_eq!(peg.requirement_id, row.id);
        assert_eq!(peg.supply, SupplyRef::Planned(order.id));
        assert_eq!(peg.pegging_type, PeggingType::Soft);
        assert_eq!(peg.pegged_qty, Decimal::from(quantity));
        assert_eq!(peg.effective_avail_date, Some(day(finish)));
        assert!(!peg.supply_uncertain && !peg.late);
    }
    assert_eq!(
        result.planned_orders[2].src_site_location_id.as_ref(),
        Some(&nodes[3].site_location_id)
    );
    Ok(())
}

#[test]
fn past_due_rotor_purchase_delays_the_customer_through_both_sites() -> Result<(), PlanError> {
    let (mut snapshot, _) = pumps(8);
    let result = plan(&snapshot)?;

    // Dispatch on Day 1 would require buying on Day -3. Buying today gives
    // rotors on Day 4, delivery on Day 6, motors on Day 9 and pumps on Day 11.
    let purchase = &result.planned_orders[3];
    assert!(purchase.past_due);
    assert_eq!(purchase.required_release_date, day(-3));
    assert_eq!(purchase.release_date, day(0));
    assert_eq!(purchase.available_date, day(4));
    let dates: Vec<_> = result
        .planned_orders
        .iter()
        .map(|order| order.projected_available_date)
        .collect();
    assert_eq!(dates, [11, 9, 6, 4, 6].map(|d| Some(day(d))));

    let sale = &result.requirements[0];
    assert_eq!(sale.demand, snapshot.demands[0].demand);
    assert_eq!(sale.need_date, day(8));
    assert_eq!(sale.covered_on_time_qty, Decimal::ZERO);
    assert_eq!(sale.covered_late_qty, 3.into());
    assert_eq!(sale.uncovered_qty, Decimal::ZERO);
    assert_eq!(sale.projected_coverage_date, Some(day(11)));
    assert!(sale.at_risk);
    assert!(result.peggings[0].late);
    assert_eq!(result.peggings[0].effective_avail_date, Some(day(11)));

    // Netting messages precede propagation messages in supply key order.
    let actions: Vec<_> = result
        .actions
        .iter()
        .map(|a| (a.action_type, &a.target, a.scheduled_date, a.suggested_date))
        .collect();
    let target = |id| ActionTarget::PlannedOrder(PlannedOrderId(id));
    assert_eq!(
        actions,
        [
            (
                ActionType::PastDueRelease,
                &target(4),
                Some(day(-3)),
                Some(day(0))
            ),
            (
                ActionType::LateComponent,
                &target(1),
                Some(day(8)),
                Some(day(11))
            ),
            (
                ActionType::LateComponent,
                &target(2),
                Some(day(6)),
                Some(day(9))
            ),
            (
                ActionType::LateComponent,
                &target(3),
                Some(day(3)),
                Some(day(6))
            ),
        ]
    );

    snapshot.boms[0].components.reverse();
    snapshot.boms.reverse();
    snapshot.sources.reverse();
    snapshot.policies.reverse();
    snapshot.sites.reverse();
    assert_eq!(plan(&snapshot)?, result);
    Ok(())
}

#[test]
fn hard_pegs_follow_allocation_order_before_soft_pegs_in_need_order() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("part");
    b.buy(&item, 5);
    let early = b.sale(&item, 4, 1);
    let later = b.sale(&item, 2, 2);
    let reserved = b.hard_inventory(&item, 1);
    let blocked = b.blocked_inventory(&item, 1);
    b.hard_allocation(&blocked, &later, 1);
    b.hard_allocation(&reserved, &early, 1);
    let free = b.free_stock(&item, 1);
    let receipt = b.po(&item, 1, 1);
    let mut snapshot = b.build();
    snapshot.hard_allocations.reverse();
    snapshot.demands.reverse();
    let result = plan(&snapshot)?;

    let pegs: Vec<_> = result
        .peggings
        .iter()
        .map(|p| (p.requirement_id, p.pegging_type, &p.supply))
        .collect();
    assert_eq!(
        pegs,
        [
            (ReqId(2), PeggingType::Hard, &blocked),
            (ReqId(1), PeggingType::Hard, &reserved),
            (ReqId(1), PeggingType::Soft, &free),
            (ReqId(1), PeggingType::Soft, &receipt),
            (
                ReqId(1),
                PeggingType::Soft,
                &SupplyRef::Planned(PlannedOrderId(1))
            ),
            (
                ReqId(2),
                PeggingType::Soft,
                &SupplyRef::Planned(PlannedOrderId(2))
            ),
        ]
    );
    Ok(())
}

#[test]
fn validation_rejects_zero_demand_before_fixed_lot_sizing() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("part");
    b.buy(&item, 1);
    b.sale(&item, 0, 2);
    let mut snapshot = b.build();
    snapshot.policies[0].lot_sizing_rule = LotSizingRule::Foq;
    snapshot.policies[0].fixed_order_qty = Some(5.into());

    let Err(error) = plan(&snapshot) else {
        unreachable!("zero demand must fail validation");
    };
    assert_eq!(
        error.invalid_quantity(),
        Some(("demand quantity", Decimal::ZERO))
    );
    snapshot.demands[0].quantity = Decimal::ONE;
    let result = plan(&snapshot)?;
    assert_eq!(result.planned_orders.len(), 1);
    assert_eq!(result.planned_orders[0].quantity, Decimal::from(5));
    Ok(())
}

fn purchase_policy() -> PlanningSnapshot {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    b.build()
}

#[test]
fn fixed_and_period_targets_respect_min_max_and_multiple() -> Result<(), PlanError> {
    // Only 6 and 8 are legal. Each target of 10 splits into two lots of 6.
    for (rule, first, second, count) in [
        (LotSizingRule::Foq, 13, 11, 4),
        (LotSizingRule::Foq, 11, 1, 2),
        (LotSizingRule::Poq, 2, 8, 2),
    ] {
        let mut b = SnapshotBuilder::default();
        let item = b.item("gear");
        b.buy(&item, 0);
        b.sale(&item, first, 1);
        b.sale(&item, second, 2);
        let mut snapshot = b.build();
        let policy = &mut snapshot.policies[0];
        policy.lot_sizing_rule = rule;
        policy.fixed_order_qty = (rule == LotSizingRule::Foq).then_some(Decimal::TEN);
        policy.period_order_days = (rule == LotSizingRule::Poq).then_some(2);
        let source = &mut snapshot.sources[0];
        source.min_order_qty = 5.into();
        source.max_order_qty = Some(9.into());
        source.order_multiple = Some(Decimal::TWO);

        let result = plan(&snapshot)?;
        assert_eq!(result.planned_orders.len(), count);
        for (index, order) in (1..).zip(&result.planned_orders) {
            let separate = rule == LotSizingRule::Poq;
            assert_eq!(order.split_index, if separate { 1 } else { index });
            assert_eq!(order.quantity, Decimal::from(6));
            assert_eq!(
                order.available_date,
                day(if separate && index == 2 { 2 } else { 1 })
            );
        }
        for row in &result.requirements {
            assert_eq!(row.covered_on_time_qty, row.required_qty);
        }
        assert!(result.peggings.iter().all(|p| p.pegged_qty > Decimal::ZERO));
    }
    Ok(())
}

#[test]
fn poq_caps_a_peak_at_the_total_shortage() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 0);
    b.sale(&item, 3, 1);
    b.sale(&item, 4, 2);
    b.sale(&item, 6, 3);
    b.po(&item, 5, 3);
    b.po(&item, 5, 3);
    let mut snapshot = b.build();
    snapshot.open_order_tolerance_days = 0;
    snapshot.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    snapshot.policies[0].period_order_days = Some(3);

    // The cumulative deficit rises from 3 to 7, then falls to 3 on D3.
    let result = plan(&snapshot)?;
    assert_eq!(result.planned_orders.len(), 1);
    let order = &result.planned_orders[0];
    assert_eq!(order.quantity, Decimal::from(3));
    assert_eq!(order.available_date, day(1));
    assert_eq!(result.requirements.len(), 3);
    for (row, (qty, late)) in result.requirements.iter().zip([(3, 0), (0, 4), (6, 0)]) {
        assert_eq!(row.covered_on_time_qty, Decimal::from(qty));
        assert_eq!(row.covered_late_qty, Decimal::from(late));
        assert_eq!(row.uncovered_qty, Decimal::ZERO);
    }
    Ok(())
}

#[test]
fn poq_counts_only_free_balances_once_and_excludes_the_end_date() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 0);
    b.free_stock(&item, 1);
    b.sale(&item, 4, 1);
    b.sale(&item, 2, 2);
    let third = b.sale(&item, 10, 3);
    let outside = b.sale(&item, 8, 4);
    let reserved = b.hard_inventory(&item, 1);
    b.hard_allocation(&reserved, &third, 1);
    let po = b.po(&item, 10, 2);
    b.hard_allocation(&po, &outside, 3);
    b.undated_po(&item, 20);
    let mut snapshot = b.build();
    snapshot.open_order_tolerance_days = 0;
    snapshot.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    snapshot.policies[0].period_order_days = Some(3);

    // Free demand is 3, 2, 9. The 7 free units on D2 give deficits 3, -2, 7.
    let result = plan(&snapshot)?;
    snapshot.demands.reverse();
    snapshot.supplies.reverse();
    snapshot.hard_allocations.reverse();
    assert_eq!(plan(&snapshot)?, result);
    let lots: Vec<_> = result
        .planned_orders
        .iter()
        .map(|o| (o.available_date, o.quantity))
        .collect();
    assert_eq!(lots, [(day(1), 3.into()), (day(3), 9.into())]);
    Ok(())
}

#[test]
fn f9_future_production_is_only_for_retained_inputs() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let motor = b.item("motor");
    b.buy(&pump, 0);
    b.buy(&motor, 4);
    let sale = b.sale(&pump, 1, 1);
    let job = b.work_order(&pump, 1, 3, 4, Some(1));
    b.hard_allocation(&job, &sale, 1);
    let retained = b.work_order_input(&job, &motor, 1, 3);
    let ordinary = b.sale(&motor, 1, 1);
    let stock = b.free_stock(&motor, 1);
    let production = b.work_order(&motor, 5, 2, 2, Some(0));
    let mut s = b.build();
    s.retained_orders
        .insert(s.supplies[1].dependent_order().expect("verified motor job"));
    s.display_horizon_date = day(1);
    s.calc_horizon_date = day(1);
    s.policies[1].safety_stock_qty = Decimal::ONE;
    s.policies[1].safety_stock_policy = SafetyStockPolicy::Hard;
    s.policies[1].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[1].period_order_days = Some(4);
    let result = plan(&s)?;
    for (input, supply) in [(retained, production.clone()), (ordinary, stock)] {
        let row = result.requirement(&input).expect("motor input");
        assert_eq!(
            result.pegs(row.id).next().expect("motor peg").supply,
            supply
        );
    }
    let lots: Vec<_> = result
        .planned_orders_for_node(&motor)
        .map(|lot| (lot.available_date, lot.quantity))
        .collect();
    assert_eq!(lots, [(day(4), Decimal::ONE)]);
    let breaches: Vec<_> = result
        .actions_by_type(ActionType::Shortage)
        .filter(|a| a.node == motor)
        .map(|a| (a.scheduled_date, a.suggested_date))
        .collect();
    assert_eq!(breaches, [(Some(day(1)), Some(day(4)))]);
    let policy = &mut s.policies[1];
    policy.planning_method = PlanningMethod::Rop;
    policy.lot_sizing_rule = LotSizingRule::Foq;
    policy.reorder_point_qty = Some(Decimal::ONE);
    policy.fixed_order_qty = Some(Decimal::ONE);
    policy.period_order_days = None;
    assert_eq!(plan(&s)?.planned_orders_for_node(&motor).count(), 1);

    // An open job past its receipt date still covers the need. Without a date
    // it is uncertain.
    s.supplies[1].fixed_receipt_date = Some(day(-1));
    assert!(plan(&s)?.peggings.iter().any(|p| p.supply == production));
    s.supplies[1].fixed_receipt_date = None;
    s.supplies[1].available_date = None;
    assert!(!plan(&s)?.peggings.iter().any(|p| p.supply == production));
    Ok(())
}

#[test]
fn f9_r5_future_orders_without_retained_needs_do_not_cover_sales_or_stock() -> Result<(), PlanError>
{
    let mut b = SnapshotBuilder::default();
    let origin = b.site(&ExtKey("daily".into()));
    let items = [
        b.item("firm planned work order"),
        b.item("firm planned transfer order"),
        b.item("work order"),
        b.item("awaiting dispatch"),
    ];
    // D2 beats the earliest new purchase on D3 if a future order leaks into netting.
    for item in &items {
        b.buy(item, 3);
        b.sale(item, 1, 1);
    }
    b.firm_planned_order(&items[0], 1, 2, OrderType::Work);
    b.firm_planned_order(&items[1], 1, 2, OrderType::Transfer);
    b.work_order(&items[2], 1, 2, 2, Some(0));
    b.transfer_awaiting_dispatch("line", &items[3], &origin, 1, 2, 2);
    let mut s = b.build();
    s.supplies[1].src_site_location_id = Some(origin);
    s.display_horizon_date = day(1);
    s.calc_horizon_date = day(1);
    // Extraction omits the D2 dispatch along with the other future inputs.
    s.demands.retain(|d| d.need_date <= s.calc_horizon_date);
    assert!(s.retained_orders.is_empty());

    let check = |snapshot: &PlanningSnapshot, trigger| -> Result<(), PlanError> {
        let result = plan(snapshot)?;
        for item in &items {
            let lots: Vec<_> = result
                .planned_orders_for_node(item)
                .map(|lot| (lot.trigger_type, lot.quantity, lot.available_date))
                .collect();
            assert_eq!(lots, [(trigger, Decimal::ONE, day(3))], "{item:?}");
        }
        assert_eq!(result.peggings.len(), snapshot.demands.len());
        assert!(
            result
                .peggings
                .iter()
                .all(|p| matches!(p.supply, SupplyRef::Planned(_)))
        );
        Ok(())
    };
    check(&s, TriggerType::MrpShortage)?;

    // Evaluate each stock policy without sales.
    s.demands.clear();
    for policy in &mut s.policies {
        policy.safety_stock_qty = Decimal::ONE;
    }
    check(&s, TriggerType::SafetyStockRefill)?;

    for policy in &mut s.policies {
        policy.safety_stock_qty = Decimal::ZERO;
        policy.planning_method = PlanningMethod::Rop;
        policy.lot_sizing_rule = LotSizingRule::Foq;
        policy.reorder_point_qty = Some(Decimal::ZERO);
        policy.fixed_order_qty = Some(Decimal::ONE);
    }
    check(&s, TriggerType::RopTrigger)
}

#[test]
fn t1_reserved_transfer_dispatch_uses_the_origin_purchase() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let site = b.site(&ExtKey("daily".into()));
    let destination = b.item("part");
    let origin = b.item_at("part", &site);
    b.buy(&destination, 0);
    b.buy(&origin, 0);
    let sale = b.sale(&destination, 1, 1);
    let (transfer, dispatch) = b.transfer_awaiting_dispatch("line", &destination, &site, 1, 2, 3);
    b.hard_allocation(&transfer, &sale, 1);
    let po = b.po(&origin, 1, 2);
    let mut s = b.build();
    s.display_horizon_date = day(1);
    s.calc_horizon_date = day(1);

    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 0);
    let row = result.requirement(&dispatch).expect("D2 dispatch");
    assert_eq!(row.covered_on_time_qty, Decimal::ONE);
    assert_eq!(result.pegs(row.id).next().expect("origin peg").supply, po);
    assert_eq!(
        result
            .requirement(&sale)
            .expect("sale")
            .projected_coverage_date,
        Some(day(3))
    );
    Ok(())
}

#[test]
fn t2_planned_motor_for_a_reserved_job_uses_the_gear_purchase() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let motor = b.item("motor");
    let gear = b.item("gear");
    b.buy(&pump, 0);
    let bom = b.bom(&motor);
    b.component(&bom, &gear, 1);
    b.make(&motor, &bom, 0);
    b.buy(&gear, 0);
    let sale = b.sale(&pump, 1, 1);
    let job = b.work_order(&pump, 1, 2, 3, Some(1));
    b.hard_allocation(&job, &sale, 1);
    b.work_order_input(&job, &motor, 1, 2);
    let po = b.po(&gear, 1, 2);
    let mut s = b.build();
    s.display_horizon_date = day(1);
    s.calc_horizon_date = day(1);

    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    let lot = &result.planned_orders[0];
    assert_eq!(lot.node, motor);
    assert_eq!(lot.quantity, Decimal::ONE);
    let row = result
        .requirement(&DemandRef::PlannedWorkOrder(lot.id))
        .expect("motor input");
    assert_eq!(row.need_date, day(2));
    assert_eq!(result.pegs(row.id).next().expect("gear peg").supply, po);
    Ok(())
}

#[test]
fn t3_motor_purchase_restores_the_floor_after_the_reserved_job() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let motor = b.item("motor");
    b.buy(&pump, 0);
    b.buy(&motor, 0);
    let sale = b.sale(&pump, 1, 1);
    let job = b.work_order(&pump, 1, 2, 3, Some(1));
    b.hard_allocation(&job, &sale, 1);
    let input = b.work_order_input(&job, &motor, 1, 2);
    b.free_stock(&motor, 1);
    let po = b.po(&motor, 1, 2);
    let mut s = b.build();
    s.display_horizon_date = day(1);
    s.calc_horizon_date = day(1);
    s.policies[1].safety_stock_qty = Decimal::ONE;

    for policy in [SafetyStockPolicy::Soft, SafetyStockPolicy::Hard] {
        s.policies[1].safety_stock_policy = policy;
        let result = plan(&s)?;
        let row = result.requirement(&input).expect("motor input");
        assert_eq!(row.covered_on_time_qty, Decimal::ONE);
        assert_eq!(result.pegs(row.id).next().expect("motor peg").supply, po);
        assert_eq!(result.planned_orders.len(), 0);
        assert!(
            !result
                .actions
                .iter()
                .any(|a| a.node == motor && a.action_type == ActionType::Shortage)
        );
    }
    // A lock for a later sale alone cannot extend receipt eligibility.
    s.demands[0].need_date = day(3);
    let unrelated = plan(&s)?;
    let refills: Vec<_> = unrelated
        .planned_orders_for_node(&motor)
        .map(|lot| (lot.trigger_type, lot.quantity))
        .collect();
    assert_eq!(refills, [(TriggerType::SafetyStockRefill, Decimal::ONE)]);
    Ok(())
}

#[test]
fn t4_future_sale_does_not_extend_receipt_eligibility_through_two_jobs() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let a = b.item("A");
    let part_b = b.item("B");
    let c = b.item("C");
    b.buy(&a, 0);
    b.buy(&part_b, 0);
    let sale = b.sale(&a, 1, 5);
    let first = b.work_order(&a, 1, 4, 5, Some(1));
    let input = b.work_order_input(&first, &part_b, 1, 4);
    let second = b.work_order(&part_b, 1, 3, 4, Some(1));
    let leaf = b.work_order_input(&second, &c, 1, 3);
    b.hard_allocation(&second, &input, 1);
    b.hard_allocation(&first, &sale, 1);
    let po = b.po(&c, 1, 3);
    let mut s = b.build();
    s.policies[2].planning_method = PlanningMethod::None;
    s.display_horizon_date = day(1);
    s.calc_horizon_date = day(1);

    let result = plan(&s)?;
    let row = result.requirement(&leaf).expect("C input");
    assert_eq!(row.uncovered_qty, Decimal::ONE);
    assert_eq!(result.pegs(row.id).count(), 0);
    // The same hard chain is eligible when its sale falls inside the horizon.
    s.demands[0].need_date = day(1);
    let current = plan(&s)?;
    let row = current.requirement(&leaf).expect("retained C input");
    assert_eq!(current.pegs(row.id).next().expect("C peg").supply, po);
    s.hard_allocations.reverse();
    s.demands.reverse();
    assert_eq!(plan(&s)?, current);
    Ok(())
}

#[test]
fn v1_later_purchase_cannot_replace_an_ordinary_refill() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let motor = b.item("motor");
    b.buy(&pump, 0);
    b.buy(&motor, 0);
    let sale = b.sale(&pump, 1, 1);
    let job = b.work_order(&pump, 1, 2, 5, Some(3));
    b.hard_allocation(&job, &sale, 1);
    b.work_order_input(&job, &motor, 1, 2);
    let last = b.work_order_input(&job, &motor, 1, 4);
    let other = b.work_order(&pump, 1, 3, 4, Some(1));
    b.work_order_input(&other, &motor, 1, 3);
    b.free_stock(&motor, 1);
    let po = b.po(&motor, 2, 3);
    let mut s = b.build();
    s.display_horizon_date = day(1);
    s.calc_horizon_date = day(1);
    s.policies[1].safety_stock_qty = Decimal::ONE;

    let result = plan(&s)?;
    let refills: Vec<_> = result
        .planned_orders_for_node(&motor)
        .map(|lot| (lot.available_date, lot.quantity))
        .collect();
    assert_eq!(refills, [(day(2), Decimal::ONE), (day(3), Decimal::ONE)]);
    assert!(
        result
            .planned_orders
            .iter()
            .all(|lot| lot.trigger_type == TriggerType::SafetyStockRefill)
    );
    let row = result.requirement(&last).expect("D4 retained input");
    assert_eq!(result.pegs(row.id).next().expect("D3 receipt").supply, po);
    Ok(())
}

#[test]
fn v2_one_day_poq_replaces_only_the_stock_used_by_the_ordinary_job() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let motor = b.item("motor");
    b.buy(&pump, 0);
    b.buy(&motor, 0);
    let sale = b.sale(&pump, 1, 1);
    let job = b.work_order(&pump, 1, 2, 3, Some(1));
    b.hard_allocation(&job, &sale, 1);
    let retained = b.work_order_input(&job, &motor, 1, 2);
    let other = b.work_order(&pump, 1, 3, 4, Some(1));
    let ordinary = b.work_order_input(&other, &motor, 1, 3);
    let stock = b.free_stock(&motor, 1);
    let po = b.po(&motor, 1, 2);
    let mut s = b.build();
    s.display_horizon_date = day(1);
    s.calc_horizon_date = day(1);
    s.policies[1].safety_stock_qty = Decimal::ONE;
    s.policies[1].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[1].period_order_days = Some(1);

    let result = plan(&s)?;
    let lots: Vec<_> = result
        .planned_orders_for_node(&motor)
        .map(|lot| (lot.available_date, lot.quantity))
        .collect();
    assert_eq!(lots, [(day(3), Decimal::ONE)]);
    for (input, supply) in [(retained, po), (ordinary, stock)] {
        let row = result.requirement(&input).expect("motor input");
        assert_eq!(
            result.pegs(row.id).next().expect("motor peg").supply,
            supply
        );
    }
    Ok(())
}

#[test]
fn v3_retained_purchase_restores_the_floor_before_the_job() -> Result<(), PlanError> {
    check_retained_purchase_breach(1)
}

#[test]
fn v4_retained_purchase_restores_the_floor_between_needs() -> Result<(), PlanError> {
    check_retained_purchase_breach(2)
}

fn check_retained_purchase_breach(stock: i32) -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let motor = b.item("motor");
    b.buy(&pump, 0);
    b.buy(&motor, 4);
    let sale = b.sale(&pump, 1, 1);
    let job = b.work_order(&pump, 1, 3, 4, Some(1));
    b.hard_allocation(&job, &sale, 1);
    let input = b.work_order_input(&job, &motor, 1, 3);
    b.free_stock(&motor, stock);
    b.sale(&motor, 1, 1);
    let po = b.po(&motor, 1, 2);
    let mut s = b.build();
    s.display_horizon_date = day(1);
    s.calc_horizon_date = day(1);
    s.policies[1].safety_stock_qty = stock.into();
    s.policies[1].safety_stock_policy = SafetyStockPolicy::Hard;

    let result = plan(&s)?;
    let breaches: Vec<_> = result
        .actions_by_type(ActionType::Shortage)
        .filter(|a| a.node == motor)
        .map(|a| (a.scheduled_date, a.suggested_date, a.scheduled_qty))
        .collect();
    assert_eq!(breaches, [(Some(day(1)), Some(day(4)), Some(Decimal::ONE))]);
    let peg = result
        .requirement(&input)
        .and_then(|row| result.pegs(row.id).next());
    assert_eq!(peg.map(|p| &p.supply), Some(&po));
    assert_eq!(result.planned_orders.len(), 1);
    assert_eq!(result.planned_orders[0].available_date, day(4));
    assert_eq!(result.planned_orders[0].quantity, Decimal::ONE);
    Ok(())
}

#[test]
fn future_job_does_not_extend_receipt_eligibility_for_an_ordinary_sale() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let motor = b.item("motor");
    b.buy(&pump, 0);
    let sale = b.sale(&pump, 1, 1);
    let job = b.work_order(&pump, 1, 2, 3, Some(1));
    b.hard_allocation(&job, &sale, 1);
    b.work_order_input(&job, &motor, 1, 2);
    let ordinary = b.sale(&motor, 1, 1);
    let other = b.work_order(&pump, 1, 2, 3, Some(1));
    let unrelated = b.work_order_input(&other, &motor, 1, 2);
    // Direct snapshots can also include locks for sales beyond the cutoff.
    let future_sale = b.sale(&pump, 1, 3);
    b.hard_allocation(&other, &future_sale, 1);
    b.po(&motor, 2, 2);
    let mut s = b.build();
    s.policies[1].planning_method = PlanningMethod::None;
    s.display_horizon_date = day(1);
    s.calc_horizon_date = day(1);
    let result = plan(&s)?;
    for demand in [ordinary, unrelated] {
        let row = result.requirement(&demand).expect("expected motor demand");
        assert_eq!(row.uncovered_qty, Decimal::ONE);
        assert_eq!(result.pegs(row.id).count(), 0);
    }
    Ok(())
}

#[test]
fn period_lot_excludes_a_future_input_with_its_own_on_time_receipt() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let motor = b.item("motor");
    b.buy(&pump, 0);
    b.buy(&motor, 0);
    let sale = b.sale(&pump, 1, 1);
    let job = b.work_order(&pump, 1, 2, 4, Some(2));
    b.hard_allocation(&job, &sale, 1);
    b.work_order_input(&job, &motor, 1, 2);
    let second = b.work_order_input(&job, &motor, 1, 3);
    let receipt = b.po_release(&motor, 1, 3);
    let mut s = b.build();
    s.policies[1].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[1].period_order_days = Some(2);
    s.display_horizon_date = day(0);
    s.calc_horizon_date = day(1);
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    assert_eq!(result.planned_orders[0].quantity, Decimal::ONE);
    // The D3 receipt takes precedence over the D2 fixed lot's surplus.
    s.policies[1].lot_sizing_rule = LotSizingRule::Foq;
    s.policies[1].period_order_days = None;
    s.policies[1].fixed_order_qty = Some(Decimal::TWO);
    let fixed = plan(&s)?;
    assert_eq!(fixed.planned_orders.len(), 1);
    let row = fixed.requirement(&second).expect("D3 motor input");
    assert_eq!(row.covered_on_time_qty, Decimal::ONE);
    assert_eq!(fixed.pegs(row.id).next().expect("D3 peg").supply, receipt);

    // Without the receipt, the same fixed lot still covers both days.
    s.supplies.pop();
    let fixed = plan(&s)?;
    assert_eq!(fixed.planned_orders.len(), 1);
    let lot = &fixed.planned_orders[0];
    assert_eq!(lot.available_date, day(2));
    assert_eq!(
        fixed
            .peggings
            .iter()
            .filter(|peg| peg.supply == SupplyRef::Planned(lot.id))
            .count(),
        2
    );
    Ok(())
}

#[test]
fn future_input_cannot_rely_on_a_job_with_unverified_inputs() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let motor = b.item("motor");
    b.buy(&pump, 0);
    b.buy(&motor, 0);
    let sale = b.sale(&pump, 1, 1);
    let job = b.work_order(&pump, 1, 2, 3, Some(1));
    b.hard_allocation(&job, &sale, 1);
    b.work_order_input(&job, &motor, 1, 2);
    b.work_order(&motor, 1, 2, 2, Some(0));
    let mut s = b.build();
    s.display_horizon_date = day(1);
    s.calc_horizon_date = day(1);
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    assert_eq!(result.planned_orders[0].node, motor);
    Ok(())
}

#[test]
fn rop_excludes_undated_and_beyond_horizon_supply() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 2);
    b.undated_po(&item, 10);
    b.po(&item, 10, 181);
    let mut snapshot = b.build();
    let policy = &mut snapshot.policies[0];
    policy.planning_method = PlanningMethod::Rop;
    policy.reorder_point_qty = Some(Decimal::ZERO);
    policy.lot_sizing_rule = LotSizingRule::Foq;
    policy.fixed_order_qty = Some(5.into());

    let result = plan(&snapshot)?;
    assert_eq!(result.planned_orders.len(), 1);
    assert_eq!(result.planned_orders[0].quantity, Decimal::from(5));
    assert!(result.requirements.is_empty());
    assert!(result.peggings.is_empty());
    snapshot.supplies[0].revised_eta_date = Some(day(5));
    assert!(plan(&snapshot)?.planned_orders.is_empty());
    Ok(())
}

#[test]
fn rop_min_max_splits_the_deficit_after_hard_matches() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 3);
    let due = b.sale(&item, 6, -1);
    let future = b.sale(&item, 8, 7);
    let stock = b.hard_inventory(&item, 2);
    let po = b.po(&item, 10, 5);
    b.hard_allocation(&stock, &due, 2);
    b.hard_allocation(&po, &future, 8);
    let mut snapshot = b.build();
    let policy = &mut snapshot.policies[0];
    policy.planning_method = PlanningMethod::Rop;
    policy.reorder_point_qty = Some(Decimal::ZERO);
    policy.lot_sizing_rule = LotSizingRule::MinMax;
    policy.max_stock_qty = Some(12.into());
    let source = &mut snapshot.sources[0];
    source.min_order_qty = 5.into();
    source.max_order_qty = Some(9.into());
    source.order_multiple = Some(Decimal::TWO);

    // Two free PO units minus four overdue units gives IP -2 and a target of 14.
    let result = plan(&snapshot)?;
    let lots: Vec<_> = result
        .planned_orders
        .iter()
        .map(|o| (o.split_index, o.quantity))
        .collect();
    assert_eq!(lots, [(1, 8.into()), (2, 6.into())]);
    assert!(
        result
            .planned_orders
            .iter()
            .all(|o| o.trigger_type == TriggerType::RopTrigger)
    );
    assert_eq!(
        result.peggings[2].supply,
        SupplyRef::Planned(result.planned_orders[0].id)
    );
    assert_eq!(result.peggings[2].pegged_qty, Decimal::from(4));
    Ok(())
}

#[test]
fn empty_common_pool_reorders_on_the_next_open_day_and_explodes_each_lot() -> Result<(), PlanError>
{
    let mut b = SnapshotBuilder::default();
    let kit = b.item("kit");
    let part = b.item("part");
    let bom = b.bom(&kit);
    b.component(&bom, &part, 2);
    b.make(&kit, &bom, 2);
    b.buy(&part, 0);
    let project = PoolNodeKey {
        demand_pool_id: ExtKey("project".into()),
        ..kit.clone()
    };
    b.sale(&project, 3, 0);
    let mut snapshot = b.build();
    snapshot.calendars[0].exceptions.insert(day(0), false);
    let policy = &mut snapshot.policies[0];
    policy.planning_method = PlanningMethod::Rop;
    policy.reorder_point_qty = Some(Decimal::ZERO);
    policy.lot_sizing_rule = LotSizingRule::Foq;
    policy.fixed_order_qty = Some(5.into());
    policy.gr_processing_days = 1;
    snapshot.sources[0].max_order_qty = Some(3.into());
    let result = plan(&snapshot)?;
    let lots: Vec<_> = result.planned_orders_for_node(&kit).collect();
    assert_eq!(lots.len(), 2);
    for (order, qty) in lots.into_iter().zip([3, 2]) {
        assert_eq!(order.trigger_type, TriggerType::RopTrigger);
        assert_eq!(order.quantity, Decimal::from(qty));
        assert_eq!(order.release_date, day(1));
        assert_eq!(order.available_date, day(4));
        assert!(!order.past_due);
        let Some(input) = result.requirement(&DemandRef::PlannedWorkOrder(order.id)) else {
            unreachable!("each make lot needs a component requirement");
        };
        assert_eq!(input.node, part);
        assert_eq!(input.need_date, day(1));
        assert_eq!(input.required_qty, Decimal::from(qty * 2));
    }
    assert_eq!(result.planned_orders_for_node(&project).count(), 0);
    let shortages: Vec<_> = result.actions_by_type(ActionType::Shortage).collect();
    assert_eq!(shortages.len(), 1);
    assert_eq!(shortages[0].node, project);
    assert_eq!(shortages[0].scheduled_qty, Some(3.into()));
    Ok(())
}

#[test]
fn rop_orders_one_fixed_lot_and_leaves_the_remaining_component_shortage_visible()
-> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let kit = b.item("kit");
    let part = b.item("part");
    let bom = b.bom(&kit);
    b.component(&bom, &part, 12);
    b.make(&kit, &bom, 0);
    b.buy(&part, 2);
    b.sale(&kit, 1, 0);
    let receipt = b.po(&part, 3, 4);
    let mut snapshot = b.build();
    let policy = &mut snapshot.policies[1];
    policy.planning_method = PlanningMethod::Rop;
    policy.reorder_point_qty = Some(Decimal::TEN);
    policy.lot_sizing_rule = LotSizingRule::Foq;
    policy.fixed_order_qty = Some(5.into());

    let result = plan(&snapshot)?;
    assert_eq!(result.planned_orders.len(), 2);
    let refill = &result.planned_orders[1];
    assert_eq!(refill.trigger_type, TriggerType::RopTrigger);
    assert_eq!(refill.quantity, Decimal::from(5));
    let input = &result.requirements[1];
    assert_eq!(input.node, part);
    assert_eq!(input.covered_late_qty, Decimal::from(8));
    assert_eq!(input.uncovered_qty, Decimal::from(4));
    let pegs: Vec<_> = result.pegs(input.id).map(|p| &p.supply).collect();
    assert_eq!(pegs, [&SupplyRef::Planned(refill.id), &receipt]);
    assert!(
        result
            .actions_by_type(ActionType::Shortage)
            .any(|a| a.target == ActionTarget::Requirement(input.id)
                && a.scheduled_qty == Some(4.into()))
    );
    assert_eq!(result.planned_orders[0].projected_available_date, None);
    Ok(())
}

#[test]
fn tied_component_needs_follow_lot_sequence_even_when_sale_keys_run_backwards()
-> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let part = b.item("part");
    b.buy(&part, 1);
    // Both assemblies release their first lot on day zero.
    for name in ["kit-a", "kit-b"] {
        let kit = b.item(name);
        let bom = b.bom(&kit);
        b.component(&bom, &part, 1);
        b.make(&kit, &bom, 2);
        b.sale(&kit, 1, 2);
    }
    let mut snapshot = b.build();
    snapshot.demands[0].durable_key = "sale:Z".into();
    snapshot.demands[1].durable_key = "sale:A".into();
    snapshot.boms[0].components[0].durable_key = "Z".into();
    snapshot.boms[1].components[0].durable_key = "A".into();

    let result = plan(&snapshot)?;
    let inputs = result
        .requirements
        .iter()
        .filter(|r| r.node == part)
        .map(|r| (r.need_date, r.demand.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        inputs,
        [
            (day(0), DemandRef::PlannedWorkOrder(PlannedOrderId(1))),
            (day(0), DemandRef::PlannedWorkOrder(PlannedOrderId(2))),
        ]
    );
    Ok(())
}

#[test]
fn sale_above_the_floor_needs_one_make_lot() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("A");
    let part = b.item("B");
    let bom = b.bom(&item);
    b.component(&bom, &part, 1);
    b.make(&item, &bom, 2);
    b.free_stock(&item, 5);
    let stock = b.free_stock(&part, 3);
    let sale = b.sale(&item, 8, 2);
    let mut s = b.build();
    s.demands[0].durable_key = "sale:SO1/0000000001".into();
    s.boms[0].components[0].durable_key = "BOM1/0000000001".into();
    s.policies[0].safety_stock_qty = 3.into();
    s.policies[1].planning_method = PlanningMethod::None;

    for policy in [SafetyStockPolicy::Soft, SafetyStockPolicy::Hard] {
        s.policies[0].safety_stock_policy = policy;
        let result = plan(&s)?;
        assert_eq!(result.planned_orders.len(), 1);
        let work = &result.planned_orders[0];
        assert_eq!(work.quantity, 6.into());
        assert_eq!(work.trigger_type, TriggerType::MrpShortage);

        assert_eq!(work.projected_available_date, None);
        let Some(customer) = result.requirement(&sale) else {
            unreachable!("the sale must be present");
        };
        assert_eq!(customer.covered_on_time_qty, 5.into());
        assert!(customer.at_risk);
        assert_eq!(customer.uncovered_qty, 3.into());
        let Some(input) = result.requirement(&DemandRef::PlannedWorkOrder(work.id)) else {
            unreachable!("the customer lot needs six components");
        };
        assert_eq!(input.uncovered_qty, 3.into());
        assert_eq!(input.need_date, day(0));
        assert_eq!(input.covered_on_time_qty, 3.into());
        assert_eq!(
            result.pegs(input.id).map(|p| &p.supply).collect::<Vec<_>>(),
            [&stock]
        );
    }
    Ok(())
}

#[test]
fn a_sale_can_use_a_refill_but_the_part_follows_material_order() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    // Plan the reserve first so it wins a tie between pure refills.
    let a = b.item("customer");
    let reserve = b.item("buffer");
    let c = b.item("C");
    for parent in [&a, &reserve] {
        let bom = b.bom(parent);
        b.component(&bom, &c, 1);
        b.make(parent, &bom, 1);
    }
    b.free_stock(&c, 1);
    let sale = b.sale(&a, 1, 1);
    let mut s = b.build();
    s.policies[1].safety_stock_qty = Decimal::ONE;
    s.policies[2].planning_method = PlanningMethod::None;

    // Also exercise a mixed lot and a sale with lower numeric precedence.
    for (lot, priority) in [(1, 0), (2, 0), (1, 1)] {
        s.policies[0].safety_stock_qty = lot.into();
        s.opening_stock[0].free_qty = lot.into();
        s.demands[0].priority = priority;
        let result = plan(&s)?;
        let Some(customer) = result.requirement(&sale) else {
            unreachable!("the sale must be present");
        };
        let Some(work) = result.planned_orders_for_node(&a).next() else {
            unreachable!("the customer item needs an opening refill");
        };
        assert_eq!(work.trigger_type, TriggerType::SafetyStockRefill);
        assert_eq!(work.quantity, Decimal::from(lot));
        assert_eq!(
            result.pegs(customer.id).next().map(|p| &p.supply),
            Some(&SupplyRef::Planned(work.id))
        );
        assert_eq!(customer.covered_on_time_qty, Decimal::ZERO);
        assert_eq!(work.projected_available_date, None);
        let Some(other) = result.planned_orders_for_node(&reserve).next() else {
            unreachable!("the buffer needs a reserve refill");
        };
        assert_eq!(other.projected_available_date, Some(day(1)));
    }
    Ok(())
}

#[test]
fn poq_lot_only_needed_for_safety_stock_yields_components_to_customers() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("A");
    let part = b.item("B");
    let bom = b.bom(&item);
    b.component(&bom, &part, 1);
    b.make(&item, &bom, 2);
    b.free_stock(&item, 1);
    b.free_stock(&part, 2);
    let assembly_sale = b.sale(&item, 2, 2);
    let part_sale = b.sale(&part, 1, 0);
    let mut s = b.build();
    s.demands[0].durable_key = "sale:A".into();
    s.demands[1].durable_key = "sale:Z".into();
    s.policies[0].safety_stock_qty = Decimal::ONE;
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(2);
    s.sources[0].max_order_qty = Some(Decimal::ONE);
    s.policies[1].planning_method = PlanningMethod::None;

    let result = plan(&s)?;
    for (sale, qty) in [(part_sale, 1), (assembly_sale, 2)] {
        let Some(customer) = result.requirement(&sale) else {
            unreachable!("the sale must be present");
        };
        assert_eq!(customer.covered_on_time_qty, Decimal::from(qty));
        assert!(!customer.at_risk);
    }
    assert_eq!(result.planned_orders.len(), 2);
    let work = &result.planned_orders[0];
    let refill = &result.planned_orders[1];
    assert_eq!(work.projected_available_date, Some(day(2)));
    assert_eq!(refill.projected_available_date, None);
    let Some(input) = result.requirement(&DemandRef::PlannedWorkOrder(refill.id)) else {
        unreachable!("the refill must need a component");
    };
    assert_eq!(input.uncovered_qty, Decimal::ONE);
    Ok(())
}

#[test]
fn poq_keeps_a_parent_refill_behind_customer_demand_for_components() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("A");
    let part = b.item("B");
    let parent = b.item("P");
    let bom = b.bom(&item);
    b.component(&bom, &part, 1);
    b.make(&item, &bom, 2);
    b.free_stock(&item, 1);
    b.free_stock(&part, 2);
    let assembly_sale = b.sale(&item, 2, 2);
    let part_sale = b.sale(&part, 1, 0);
    // Selling P from stock triggers a same-day refill that needs one A on D2.
    let parent_bom = b.bom(&parent);
    b.component(&parent_bom, &item, 1);
    b.make(&parent, &parent_bom, 0);
    b.free_stock(&parent, 1);
    b.sale(&parent, 1, 2);
    let mut s = b.build();
    s.demands[0].durable_key = "sale:A".into();
    s.demands[1].durable_key = "sale:Z".into();
    s.policies[0].safety_stock_qty = Decimal::ONE;
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(2);
    s.sources[0].max_order_qty = Some(Decimal::ONE);
    s.policies[1].planning_method = PlanningMethod::None;
    s.policies[2].safety_stock_qty = Decimal::ONE;

    let result = plan(&s)?;
    assert_eq!(result.planned_orders_for_node(&item).count(), 3);
    for (sale, qty) in [(part_sale, 1), (assembly_sale, 2)] {
        let Some(customer) = result.requirement(&sale) else {
            unreachable!("the sale must be present");
        };
        assert_eq!(customer.covered_on_time_qty, Decimal::from(qty));
    }
    Ok(())
}

#[test]
fn poq_split_ranks_the_parent_refill_between_two_sales_by_its_actual_peg() -> Result<(), PlanError>
{
    let mut b = SnapshotBuilder::default();
    let parent = b.item("P");
    let item = b.item("A");
    let part = b.item("B");
    let parent_bom = b.bom(&parent);
    b.component(&parent_bom, &item, 1);
    b.make(&parent, &parent_bom, 0);
    let bom = b.bom(&item);
    b.component(&bom, &part, 1);
    b.make(&item, &bom, 0);
    let stock = b.free_stock(&part, 2);
    let first = b.sale(&item, 1, 0);
    let second = b.sale(&item, 1, 1);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = Decimal::ONE;
    s.policies[1].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[1].period_order_days = Some(2);
    s.sources[1].max_order_qty = Some(Decimal::ONE);
    s.policies[2].planning_method = PlanningMethod::None;

    let result = plan(&s)?;
    let refill = result
        .planned_orders_for_node(&parent)
        .next()
        .expect("missing P refill");
    assert_eq!(refill.trigger_type, TriggerType::SafetyStockRefill);
    let lots: Vec<_> = result.planned_orders_for_node(&item).collect();
    assert_eq!(lots.len(), 3);
    let reserve = DemandRef::PlannedWorkOrder(refill.id);
    for (lot, demand) in lots.iter().zip([&first, &reserve, &second]) {
        assert_eq!(lot.quantity, Decimal::ONE);
        let row = result.requirement(demand).expect("missing A demand");
        assert_eq!(
            result.pegs(row.id).next().map(|p| &p.supply),
            Some(&SupplyRef::Planned(lot.id))
        );
    }
    for (sale, covered) in [(&first, Decimal::ONE), (&second, Decimal::ZERO)] {
        let row = result.requirement(sale).expect("missing sale");
        assert_eq!(
            row.covered_on_time_qty, covered,
            "sale due {}",
            row.need_date
        );
    }
    for (lot, expected) in lots.iter().zip([Some(&stock), Some(&stock), None]) {
        let input = result
            .requirement(&DemandRef::PlannedWorkOrder(lot.id))
            .expect("missing B demand");
        assert_eq!(result.pegs(input.id).next().map(|p| &p.supply), expected);
    }
    s.demands.reverse();
    s.policies.reverse();
    s.sources.reverse();
    s.boms.reverse();
    assert_eq!(plan(&s)?, result);
    Ok(())
}

#[test]
fn poq_split_uses_material_dates_before_sale_priority() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("A");
    let part = b.item("B");
    let bom = b.bom(&item);
    b.component(&bom, &part, 1);
    b.make(&item, &bom, 0);
    b.free_stock(&part, 1);
    let first = b.sale(&item, 1, 0);
    let second = b.sale(&item, 1, 1);
    let mut s = b.build();
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(2);
    s.sources[0].max_order_qty = Some(Decimal::ONE);
    s.policies[1].planning_method = PlanningMethod::None;
    s.demands[1].priority = -1;

    // D0 comes before D1 even though the D1 sale has higher priority.
    let result = plan(&s)?;
    assert_eq!(
        result.requirement(&second).expect("D1 sale").uncovered_qty,
        Decimal::ONE
    );
    assert_eq!(
        result
            .requirement(&first)
            .expect("D0 sale")
            .covered_on_time_qty,
        Decimal::ONE
    );
    Ok(())
}

#[test]
fn one_shortage_follows_dispatch_through_make_and_phantom_needs() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let origin = b.site(&ExtKey("daily".into()));
    let item = b.item("A");
    let source = b.item_at("A", &origin);
    let kit = b.item_at("kit", &origin);
    let part = b.item_at("B", &origin);
    b.transfer(&item, &origin, 2);
    let bom = b.bom(&source);
    b.component(&bom, &kit, 1);
    b.make(&source, &bom, 0);
    let kit_bom = b.bom(&kit);
    b.component(&kit_bom, &part, 1);
    b.make(&kit, &kit_bom, 0);
    b.free_stock(&item, 5);
    b.free_stock(&part, 3);
    b.sale(&item, 8, 2);
    let mut s = b.build();
    s.demands[0].durable_key = "sale:SO1/0000000001".into();
    s.policies[0].safety_stock_qty = 3.into();

    s.policies[2].phantom = true;
    s.policies[3].planning_method = PlanningMethod::None;

    for priority in [0, 1] {
        s.demands[0].priority = priority;
        let result = plan(&s)?;
        let transfers: Vec<_> = result.planned_orders_for_node(&item).collect();
        assert_eq!(transfers.len(), 1);
        assert_eq!(transfers[0].quantity, 6.into());
        assert_eq!(transfers[0].trigger_type, TriggerType::MrpShortage);
        assert_eq!(transfers[0].projected_available_date, None);
        let input = result.requirements.iter().find(|r| r.node == part).unwrap();
        assert_eq!(input.covered_on_time_qty, 3.into());
        assert_eq!(input.uncovered_qty, 3.into());
    }
    Ok(())
}

#[test]
fn a_late_firm_order_refills_the_stock_after_the_sale() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 2);
    b.free_stock(&item, 10);
    b.sale(&item, 8, 0);
    b.firm_planned_order(&item, 3, 5, OrderType::Purchase);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = 5.into();
    let result = plan(&s)?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.requirements[0].covered_on_time_qty, 8.into());
    assert!(result.actions.is_empty(), "{:?}", result.actions);
    Ok(())
}

#[test]
fn engineering_hold_reports_a_hard_floor_breach_after_customer_coverage() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("custom");
    b.free_stock(&item, 10);
    b.sale(&item, 8, 0);
    let mut s = b.build();
    let policy = &mut s.policies[0];
    policy.requires_engineering_def = true;
    policy.safety_stock_qty = 5.into();
    policy.safety_stock_policy = SafetyStockPolicy::Hard;
    let result = plan(&s)?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.requirements.len(), 1);
    assert_eq!(result.requirements[0].covered_on_time_qty, 8.into());
    assert!(!result.requirements[0].at_risk);
    assert_eq!(result.actions.len(), 1);
    let breach = &result.actions[0];
    assert_eq!(breach.node, item);
    assert_eq!(breach.target, ActionTarget::ItemSitePool);
    assert_eq!(breach.action_type, ActionType::Shortage);
    assert_eq!(breach.scheduled_date, Some(day(0)));
    assert_eq!(breach.scheduled_qty, Some(3.into()));
    assert_eq!(breach.suggested_date, None);

    // A held item still has a floor when there are no input rows for its pool.
    s.demands.clear();
    s.opening_stock.clear();
    let empty = plan(&s)?;
    assert!(empty.requirements.is_empty());
    assert!(empty.planned_orders.is_empty());
    assert_eq!(empty.actions.len(), 1);
    assert_eq!(empty.actions[0].action_type, ActionType::Shortage);
    assert_eq!(empty.actions[0].scheduled_qty, Some(5.into()));
    Ok(())
}

#[test]
fn hard_safety_stock_reports_a_rop_breach_without_a_second_order() -> Result<(), PlanError> {
    let mut s = purchase_policy();
    let policy = &mut s.policies[0];
    policy.planning_method = PlanningMethod::Rop;
    policy.lot_sizing_rule = LotSizingRule::MinMax;
    policy.reorder_point_qty = Some(10.into());
    policy.max_stock_qty = Some(25.into());
    policy.safety_stock_policy = SafetyStockPolicy::Hard;
    policy.safety_stock_qty = 9.into();
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    assert_eq!(
        result.planned_orders[0].trigger_type,
        TriggerType::RopTrigger
    );
    assert_eq!(result.planned_orders[0].quantity, Decimal::from(25));
    assert_eq!(result.actions.len(), 1);
    let a = &result.actions[0];
    assert_eq!(a.action_type, ActionType::Shortage);
    assert_eq!(a.target, ActionTarget::ItemSitePool);
    assert_eq!(a.scheduled_qty, Some(9.into()));
    assert_eq!(a.scheduled_date, Some(day(0)));
    assert_eq!(a.suggested_date, Some(day(1)));
    Ok(())
}

#[test]
fn safety_stock_nets_only_the_free_common_balance() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 2);
    let project = PoolNodeKey {
        demand_pool_id: ExtKey("project".into()),
        ..item.clone()
    };
    b.free_stock(&project, 1);
    b.sale(&project, 1, 0);
    let later = b.sale(&item, 4, 5);
    let receipt = b.po(&item, 6, 1);
    b.hard_allocation(&receipt, &later, 4);
    b.undated_po(&item, 8);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = 5.into();
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    let refill = &result.planned_orders[0];
    assert_eq!(refill.node, item);
    assert_eq!(refill.quantity, Decimal::from(3));
    assert_eq!(refill.available_date, day(2));
    assert_eq!(refill.trigger_type, TriggerType::SafetyStockRefill);
    assert!(result.requirements.iter().all(|r| !r.at_risk));
    Ok(())
}

#[test]
fn pending_fixed_refill_is_available_to_sales_and_only_its_residual_counts() -> Result<(), PlanError>
{
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 3);
    b.free_stock(&item, 5);
    b.sale(&item, 3, 0);
    b.sale(&item, 2, 1);
    b.sale(&item, 1, 5);
    let mut s = b.build();
    let policy = &mut s.policies[0];
    policy.safety_stock_qty = 5.into();
    policy.lot_sizing_rule = LotSizingRule::Foq;
    policy.fixed_order_qty = Some(5.into());
    let result = plan(&s)?;
    let lots: Vec<_> = result
        .planned_orders
        .iter()
        .map(|o| (o.quantity, o.available_date))
        .collect();
    assert_eq!(lots, [(5.into(), day(3)), (5.into(), day(5))]);
    assert_eq!(result.planned_orders[1].release_date, day(2));
    assert_eq!(
        result.peggings[2].supply,
        SupplyRef::Planned(result.planned_orders[0].id)
    );
    assert!(result.requirements.iter().all(|r| !r.at_risk));
    Ok(())
}

#[test]
fn poq_includes_the_floor_and_counts_pending_supply_once() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 2);
    b.po(&item, 2, 1);
    b.sale(&item, 4, 2);
    b.sale(&item, 3, 3);
    let mut s = b.build();
    s.open_order_tolerance_days = 0;
    let policy = &mut s.policies[0];
    policy.safety_stock_qty = 5.into();
    policy.lot_sizing_rule = LotSizingRule::Poq;
    policy.period_order_days = Some(4);
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 2);
    assert_eq!(result.planned_orders[0].quantity, 3.into());
    assert_eq!(result.planned_orders[1].quantity, 7.into());
    assert_eq!(
        result.planned_orders[1].trigger_type,
        TriggerType::MrpShortage
    );
    assert_eq!(
        result.planned_orders[0].trigger_type,
        TriggerType::SafetyStockRefill
    );
    // The two units on D1 are the only stock supporting the soft floor until D2.
    assert!(result.actions.is_empty(), "{:?}", result.actions);
    Ok(())
}

#[test]
fn poq_demand_includes_the_common_floor_in_the_peak() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 2);
    b.free_stock(&item, 5);
    b.sale(&item, 8, 2);
    b.sale(&item, 3, 3);
    b.po(&item, 1, 3);
    let mut s = b.build();
    let policy = &mut s.policies[0];
    policy.safety_stock_qty = 5.into();
    policy.safety_stock_policy = SafetyStockPolicy::Hard;
    policy.lot_sizing_rule = LotSizingRule::Poq;
    policy.period_order_days = Some(2);
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    let order = &result.planned_orders[0];
    assert_eq!(order.trigger_type, TriggerType::MrpShortage);
    assert_eq!(order.quantity, Decimal::TEN);
    assert_eq!(order.available_date, day(2));
    assert!(result.requirements.iter().all(|r| !r.at_risk));
    assert_eq!(result.actions_by_type(ActionType::Shortage).count(), 0);
    Ok(())
}

#[test]
fn hard_floor_recovery_accounts_for_later_sales_using_pending_supply() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 3);
    b.free_stock(&item, 5);
    b.sale(&item, 3, 1);
    b.po(&item, 3, 2);
    b.sale(&item, 3, 2);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = 5.into();
    s.policies[0].safety_stock_policy = SafetyStockPolicy::Hard;
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    let order = &result.planned_orders[0];
    assert_eq!(order.quantity, Decimal::from(3));
    assert_eq!(order.available_date, day(3));
    assert!(result.requirements.iter().all(|r| !r.at_risk));
    let breaches: Vec<_> = result.actions_by_type(ActionType::Shortage).collect();
    assert_eq!(breaches.len(), 1);
    let breach = breaches[0];
    assert_eq!(breach.scheduled_qty, Some(3.into()));
    assert_eq!(breach.scheduled_date, Some(day(1)));
    assert_eq!(breach.suggested_date, Some(day(3)));
    Ok(())
}

#[test]
fn hard_safety_stock_recovery_follows_actual_component_availability() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let part = b.item("part");
    let bom = b.bom(&item);
    b.component(&bom, &part, 2);
    b.make(&item, &bom, 1);
    b.buy(&part, 3);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = 5.into();
    s.policies[0].safety_stock_policy = SafetyStockPolicy::Hard;
    let result = plan(&s)?;
    assert_eq!(result.requirements.len(), 1);
    assert_eq!(result.requirements[0].required_qty, Decimal::TEN);
    assert_eq!(
        result.planned_orders[0].projected_available_date,
        Some(day(4))
    );
    let breaches: Vec<_> = result.actions_by_type(ActionType::Shortage).collect();
    assert_eq!(breaches.len(), 1);
    assert_eq!(breaches[0].scheduled_date, Some(day(0)));
    assert_eq!(breaches[0].suggested_date, Some(day(4)));

    s.policies[1].planning_method = PlanningMethod::None;
    s.sources.pop();
    let result = plan(&s)?;
    let breaches: Vec<_> = result
        .actions_by_type(ActionType::Shortage)
        .filter(|a| a.node == item)
        .collect();
    assert_eq!(breaches.len(), 1);
    assert_eq!(breaches[0].suggested_date, None);
    Ok(())
}

#[test]
fn future_sale_with_an_explicit_lock_keeps_its_peg_while_consuming_forecast()
-> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 0);
    b.forecast(&item, 1, 1);
    let sale = b.sales_release(&item, 1, 2);
    let stock = b.hard_inventory(&item, 1);
    b.hard_allocation(&stock, &sale, 1);
    let mut s = b.build();
    s.display_horizon_date = day(1);
    s.calc_horizon_date = day(1);
    let result = plan(&s)?;
    assert_eq!(result.requirements.len(), 1);
    assert_eq!(result.requirements[0].demand, sale);
    assert_eq!(result.peggings[0].supply, stock);
    assert!(result.planned_orders.is_empty());
    Ok(())
}

#[test]
fn partial_release_consumes_same_day_then_nearest_prior_forecast() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 0);
    let release = b.sales_release(&item, 1, 4);
    let stock = b.hard_inventory(&item, 1);
    b.hard_allocation(&stock, &release, 1);
    b.forecast(&item, 4, 2);
    b.forecast(&item, 3, 3);
    b.forecast(&item, 1, 4);
    let mut snapshot = b.build();
    snapshot.demands[0].fulfilled_qty = Decimal::TWO;

    let result = plan(&snapshot)?;
    let needs: Vec<_> = result
        .requirements
        .iter()
        .map(|r| (r.need_date, r.required_qty))
        .collect();
    assert_eq!(
        needs,
        [(day(2), 4.into()), (day(3), 1.into()), (day(4), 1.into())]
    );
    assert_eq!(result.peggings[0].pegging_type, PeggingType::Hard);
    assert_eq!(result.peggings[0].supply, stock);
    Ok(())
}

#[test]
fn sale_exceeding_the_window_leaves_both_outside_buckets_intact() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 0);
    b.forecast(&item, 5, 1);
    b.forecast(&item, 2, 2);
    b.sale(&item, 8, 3);
    b.forecast(&item, 1, 4);
    b.forecast(&item, 6, 5);
    let mut snapshot = b.build();
    snapshot.policies[0].forecast_consume_back_days = 1;
    snapshot.policies[0].forecast_consume_fwd_days = 1;
    let result = plan(&snapshot)?;
    let needs: Vec<_> = result
        .requirements
        .iter()
        .map(|r| (r.need_date, r.required_qty))
        .collect();
    assert_eq!(
        needs,
        [(day(1), 5.into()), (day(3), 8.into()), (day(5), 6.into())]
    );
    Ok(())
}

#[test]
fn earlier_sale_consumes_first_and_searches_forward_in_date_order() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 0);
    b.sale(&item, 2, 4);
    b.sale(&item, 3, 3);
    let first = b.forecast(&item, 2, 1);
    b.forecast(&item, 2, 3);
    b.forecast(&item, 1, 5);
    let last = b.forecast(&item, 4, 6);
    let mut snapshot = b.build();
    snapshot.policies[0].forecast_consume_back_days = 2;
    snapshot.policies[0].forecast_consume_fwd_days = 2;
    let result = plan(&snapshot)?;
    snapshot.demands.reverse();
    assert_eq!(plan(&snapshot)?, result);
    // D3 takes 2 on D3 and 1 on D1. D4 takes 1 on D5 and 1 on D6.
    let remaining: Vec<_> = result
        .requirements
        .iter()
        .filter(|row| matches!(row.demand, DemandRef::Forecast(_)))
        .map(|row| (&row.demand, row.required_qty))
        .collect();
    assert_eq!(remaining, [(&first, 1.into()), (&last, 3.into())]);
    Ok(())
}

#[test]
fn unconsumed_past_forecast_keeps_its_original_need_date() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let common = b.item("gear");
    b.buy(&common, 0);
    let past = b.forecast(&common, 5, -2);
    b.forecast(&common, 0, 0);
    let project = PoolNodeKey {
        demand_pool_id: ExtKey("project".into()),
        ..common
    };
    b.forecast(&project, 7, 1);
    let result = plan(&b.build())?;
    assert_eq!(result.requirements.len(), 1);
    let row = &result.requirements[0];
    assert_eq!(row.demand, past);
    assert_eq!(row.need_date, day(-2));
    assert_eq!(row.covered_late_qty, Decimal::from(5));
    assert_eq!(row.projected_coverage_date, Some(day(0)));
    Ok(())
}

#[test]
fn phantom_components_keep_their_own_forecast_after_explosion() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let kit = b.item("kit");
    let bolt = b.item("bolt");
    let bom = b.bom(&kit);
    b.component(&bom, &bolt, 2);
    b.make(&kit, &bom, 0);
    b.buy(&bolt, 0);
    b.sale(&kit, 2, 1);
    b.forecast(&kit, 5, 2);
    b.forecast(&bolt, 8, 3);
    let mut snapshot = b.build();
    snapshot.policies[0].phantom = true;
    let result = plan(&snapshot)?;
    let lots: Vec<_> = result
        .planned_orders_for_node(&bolt)
        .map(|o| (o.available_date, o.quantity))
        .collect();
    assert_eq!(
        lots,
        [(day(1), 4.into()), (day(2), 6.into()), (day(3), 8.into())]
    );
    Ok(())
}

#[test]
fn inactive_policy_values_and_foreign_nodes_pass() -> Result<(), PlanError> {
    let mut s = purchase_policy();
    s.policies[0].safety_stock_policy = SafetyStockPolicy::Hard;
    s.policies[0].fixed_order_qty = Some(10.into());
    s.policies[0].period_order_days = Some(2);
    plan(&s)?;
    let p = &mut s.policies[0];
    p.planning_method = PlanningMethod::None;
    p.lot_sizing_rule = LotSizingRule::Foq;
    p.safety_stock_qty = Decimal::ONE;
    p.planning_time_fence_days = 2;
    p.reschedule_in_dampener_days = 3;
    p.reschedule_out_dampener_days = 4;
    plan(&s)?;
    s.policies[0].planning_method = PlanningMethod::Mrp;
    s.sites[0].subsidiary_id.0 = "foreign".into();
    plan(&s)?;
    Ok(())
}

#[test]
fn sourcing_cycle_returns_the_closed_path() {
    let mut b = SnapshotBuilder::default();
    let a = b.item("a");
    let b_node = b.item("b");
    let c = b.item("c");
    for (parent, child) in [(&c, &b_node), (&b_node, &a), (&a, &c)] {
        let bom = b.bom(parent);
        b.component(&bom, child, 1);
        b.make(parent, &bom, 1);
    }
    let Err(error) = plan(&b.build()) else {
        unreachable!("cyclic BOMs must fail planning");
    };
    assert!(error.is_cycle());
    let path = [&a, &c, &b_node, &a].map(|node| NodeKey {
        item_id: node.item_id.clone(),
        site_location_id: node.site_location_id.clone(),
    });
    assert_eq!(error.cycle_path(), Some(path.as_slice()));
}

#[test]
fn unused_return_route_keeps_the_transfer_from_stock_free_of_cycles() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let origin = b.item("gear");
    let site = b.site(&ExtKey("daily".into()));
    let dest = b.item_at("gear", &site);
    b.transfer(&origin, &site, 1);
    b.transfer(&dest, &origin.site_location_id, 1);
    let stock = b.free_stock(&origin, 1);
    b.sale(&dest, 1, 2);
    let mut snapshot = b.build();
    assert!(plan(&snapshot).is_err_and(|error| error.is_cycle()));

    for (hold, method) in [(true, PlanningMethod::Mrp), (false, PlanningMethod::None)] {
        snapshot.policies[0].requires_engineering_def = hold;
        snapshot.policies[0].planning_method = method;
        let result = plan(&snapshot)?;
        assert_eq!(result.planned_orders.len(), 1);
        let order = &result.planned_orders[0];
        assert_eq!(order.order_type, OrderType::Transfer);
        assert_eq!(order.node, dest);
        assert_eq!(order.quantity, Decimal::ONE);
        assert_eq!(order.release_date, day(1));
        assert_eq!(order.projected_available_date, Some(day(2)));
        let Some(dispatch) = result.requirement(&DemandRef::PlannedTransferOrder(order.id)) else {
            unreachable!("a transfer needs a dispatch");
        };
        assert_eq!(dispatch.node, origin);
        assert_eq!(dispatch.need_date, day(1));
        assert_eq!(dispatch.covered_on_time_qty, Decimal::ONE);
        assert_eq!(
            result.pegs(dispatch.id).next().map(|p| &p.supply),
            Some(&stock)
        );
    }

    Ok(())
}

#[test]
fn fenced_transfer_preserves_past_due_and_uses_dispatch_and_receiving_calendars()
-> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let weekdays = b.calendar(0b001_1111);
    let site = b.site(&weekdays);
    let origin = b.item_at("gear", &site);
    let dest = b.item("gear");
    b.buy(&origin, 1);
    b.free_stock(&origin, 4);
    b.transfer(&dest, &site, 2);
    b.sale(&dest, 4, 2);
    let mut s = b.build();
    s.policies[1].planning_time_fence_days = 5;
    s.policies[1].gr_processing_days = 1;
    s.calendars[0].exceptions.insert(day(9), false);
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    let order = &result.planned_orders[0];
    // Ideal dispatch on Sunday rolls back to Friday. The fence ends on
    // Saturday, so the transfer leaves on Monday and misses a closed receipt day.
    assert_eq!(order.required_release_date, day(-3));
    assert!(order.past_due);
    assert_eq!(order.release_date, day(7));
    assert_eq!(order.receipt_date, day(10));
    assert_eq!(order.available_date, day(11));
    let Some(dispatch) = result.requirement(&DemandRef::PlannedTransferOrder(order.id)) else {
        unreachable!("a transfer needs a dispatch");
    };
    assert_eq!(dispatch.need_date, day(7));
    assert_eq!(dispatch.covered_on_time_qty, 4.into());
    assert_eq!(result.actions.len(), 1);
    assert_eq!(result.actions[0].action_type, ActionType::PastDueRelease);
    assert_eq!(result.actions[0].suggested_date, Some(day(7)));
    Ok(())
}

#[test]
fn fence_applies_to_rop_and_safety_stock_and_waits_for_pending_supply() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let weekdays = b.calendar(0b001_1111);
    b.buy(&item, 2);
    let mut s = b.build();
    s.sources[0].vendor_calendar_id = Some(weekdays);
    s.policies[0].planning_time_fence_days = 6;
    s.policies[0].safety_stock_qty = 5.into();
    for method in [PlanningMethod::Mrp, PlanningMethod::Rop] {
        if method == PlanningMethod::Rop {
            let policy = &mut s.policies[0];
            policy.planning_method = method;
            policy.reorder_point_qty = Some(0.into());
            policy.lot_sizing_rule = LotSizingRule::Foq;
            policy.fixed_order_qty = Some(5.into());
        }
        let result = plan(&s)?;
        assert_eq!(result.planned_orders.len(), 1);
        let order = &result.planned_orders[0];
        assert_eq!(order.required_release_date, day(0));
        assert!(!order.past_due);
        assert_eq!(order.release_date, day(7));
        assert_eq!(order.available_date, day(9));
        let mut firm = SnapshotBuilder::default();
        firm.firm_planned_order(&item, 5, 9, OrderType::Purchase);
        let mut pending = s.clone();
        pending.supplies = firm.build().supplies;
        assert!(plan(&pending)?.planned_orders.is_empty());
    }
    Ok(())
}

#[test]
fn hard_reservation_keeps_its_receipt_and_date_across_the_fence() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    let po = b.po(&item, 4, 8);
    let sale = b.sale(&item, 4, 2);
    let lock = b.hard_allocation(&po, &sale, 4);
    let mut s = b.build();
    let initial = plan(&s)?;
    s.policies[0].planning_time_fence_days = 3;
    let result = plan(&s)?;
    assert_eq!(initial, result);
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.peggings.len(), 1);
    let peg = &result.peggings[0];
    assert_eq!(peg.allocation_line_id.as_ref(), Some(&lock));
    assert_eq!(peg.supply, po);
    assert_eq!(peg.effective_avail_date, Some(day(8)));
    assert_eq!(result.requirements[0].covered_late_qty, 4.into());
    Ok(())
}

#[test]
fn report_a_late_transfer_on_the_need_and_cancel_the_unpegged_purchase() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let site = b.site(&ExtKey("daily".into()));
    let item = b.item("gear");
    b.buy(&item, 10);
    b.transfer_in_transit("shipped", &item, &site, 1, 3);
    b.firm_planned_order(&item, 1, 4, OrderType::Purchase);
    let stale = b.undated_po(&item, 1);
    let sale = b.sale(&item, 3, 1);
    b.hard_allocation(&stale, &sale, 1);
    b.po(&item, 1, 12);
    let result = plan(&b.build())?;
    assert_eq!(result.requirements[0].covered_late_qty, 2.into());
    assert_eq!(result.requirements[0].uncovered_qty, 1.into());
    assert_eq!(result.actions.len(), 3);
    assert!(
        result
            .actions
            .iter()
            .any(|m| m.action_type == ActionType::LateComponent
                && m.target == mrp_core::ActionTarget::Requirement(result.requirements[0].id))
    );
    let moves: Vec<_> = result
        .actions
        .iter()
        .filter(|m| m.action_type == ActionType::RescheduleIn)
        .collect();
    assert_eq!(moves.len(), 1);
    {
        let message = moves[0];
        let arrival = 4;
        assert_eq!(message.action_type, ActionType::RescheduleIn);
        assert_eq!(message.scheduled_date, Some(day(arrival)));
        assert_eq!(message.suggested_date, Some(day(1)));
    }
    assert_eq!(result.actions[0].action_type, ActionType::Cancel);
    assert_eq!(result.actions[0].suggested_qty, Some(Decimal::ZERO));
    assert_eq!(result.actions[0].scheduled_date, Some(day(12)));
    Ok(())
}

#[test]
fn reschedule_in_uses_the_first_receiving_day_before_testing_the_dampener() -> Result<(), PlanError>
{
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 6);
    let po = b.po(&item, 10, 4);
    b.sale(&item, 10, 1);
    let mut s = b.build();
    s.open_order_tolerance_days = 0;
    s.policies[0].gr_processing_days = 2;
    s.supplies[0].gr_processing_days = 2;
    s.supplies[0].available_date = Some(day(6));

    // A replacement is available on D8. The PO needs a D-1 receipt to meet D1.
    let result = plan(&s)?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.peggings[0].supply, po);
    assert_eq!(result.peggings[0].effective_avail_date, Some(day(6)));
    assert_eq!(result.actions.len(), 1);
    let advice = &result.actions[0];
    assert_eq!(advice.action_type, ActionType::RescheduleIn);
    assert_eq!(advice.scheduled_date, Some(day(4)));
    assert_eq!(advice.suggested_date, Some(day(0)));

    s.calendars[0].exceptions.insert(day(0), false);
    assert_eq!(plan(&s)?.actions[0].suggested_date, Some(day(1)));
    s.policies[0].reschedule_in_dampener_days = 3;
    assert!(plan(&s)?.actions.is_empty());
    Ok(())
}

#[test]
fn revised_eta_reports_the_delay_even_at_the_dampener() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 12);
    b.po(&item, 2, -1);
    b.sale(&item, 2, 7);
    let mut s = b.build();
    s.calendars[0].workday_mask = 0b001_1111;
    s.supplies[0].revised_eta_date = Some(day(8));
    s.supplies[0].gr_processing_days = 1;
    // Monday's demand needs a Friday receipt, four calendar days before Tuesday.
    s.policies[0].reschedule_in_dampener_days = 3;
    let result = plan(&s)?;
    assert_eq!(result.actions.len(), 1);
    let advice = &result.actions[0];
    assert_eq!(advice.action_type, ActionType::RescheduleIn);
    assert_eq!(advice.scheduled_date, Some(day(8)));
    assert_eq!(advice.suggested_date, Some(day(4)));
    assert_eq!(result.peggings[0].effective_avail_date, Some(day(9)));
    s.policies[0].reschedule_in_dampener_days = 4;
    assert_eq!(plan(&s)?.actions, result.actions);
    Ok(())
}

#[test]
fn fenced_release_after_expiry_keeps_the_need_date_source() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let source = b.buy(&item, 2);
    b.sale(&item, 10, 3);
    let mut s = b.build();
    s.display_horizon_date = day(5);
    s.calc_horizon_date = day(7);
    s.sources[0].expiration_date = Some(day(7));
    s.policies[0].planning_time_fence_days = 8;
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    let order = &result.planned_orders[0];
    assert_eq!(order.item_source_id, source);
    assert_eq!(order.release_date, day(8));
    assert_eq!(order.available_date, day(10));
    Ok(())
}

#[test]
fn same_day_receipts_follow_their_material_dates() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    b.work_order(&item, 5, 0, 4, Some(4));
    b.sale(&item, 5, 4);
    let mut s = b.build();
    s.supplies[0].durable_key = "work:001".into();
    s.policies[0].planning_time_fence_days = 3;
    s.policies[0].lot_sizing_rule = LotSizingRule::Foq;
    for (method, trigger) in [
        (PlanningMethod::Rop, TriggerType::RopTrigger),
        (PlanningMethod::Mrp, TriggerType::SafetyStockRefill),
    ] {
        let policy = &mut s.policies[0];
        policy.planning_method = method;
        if method == PlanningMethod::Rop {
            policy.reorder_point_qty = Some(5.into());
            policy.fixed_order_qty = Some(5.into());
        } else {
            // Five pending units leave one missing. A full fixed lot restores
            // the floor even after the sale uses all five existing units.
            policy.safety_stock_qty = 6.into();
            policy.fixed_order_qty = Some(6.into());
        }
        let result = plan(&s)?;
        assert_eq!(result.planned_orders.len(), 1);
        assert_eq!(result.planned_orders[0].trigger_type, trigger);
        assert_eq!(result.planned_orders[0].available_date, day(4));
        assert_eq!(result.peggings.len(), 1);
        assert_eq!(
            result.peggings[0].supply,
            SupplyRef::Planned(result.planned_orders[0].id),
            "{method:?}"
        );
        assert_eq!(result.peggings[0].pegged_qty, 5.into());
        assert!(result.actions.is_empty(), "{:?}", result.actions);
    }
    Ok(())
}

#[test]
fn transfer_advice_uses_the_last_feasible_dispatch_before_testing_the_dampener()
-> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let mondays = b.calendar(1);
    let site = b.site(&mondays);
    let origin = b.item_at("gear", &site);
    let dest = b.item("gear");
    b.buy(&origin, 0);
    b.transfer(&dest, &site, 0);
    b.free_stock(&origin, 1);
    b.transfer_awaiting_dispatch("line", &dest, &site, 1, 7, 7);
    b.sale(&dest, 1, 11);
    let mut s = b.build();
    // Friday D11 cannot improve on the scheduled Monday D7 for zero transit.
    assert!(plan(&s)?.actions.is_empty());

    // With two days in transit and one processing day, Friday D18 permits
    // Monday D14 dispatch and Wednesday D16 receipt, seven days later.
    s.supplies[0].remaining_run_days = Some(2);
    s.supplies[0].fixed_receipt_date = Some(day(9));
    s.supplies[0].gr_processing_days = 1;
    s.supplies[0].available_date = Some(day(10));
    s.demands[1].need_date = day(18);
    s.policies[1].reschedule_out_dampener_days = 6;
    let result = plan(&s)?;
    assert_eq!(result.actions.len(), 1);
    let advice = &result.actions[0];
    assert_eq!(advice.action_type, ActionType::RescheduleOut);
    assert_eq!(advice.scheduled_date, Some(day(9)));
    assert_eq!(advice.suggested_date, Some(day(16)));
    s.policies[1].reschedule_out_dampener_days = 7;
    assert!(plan(&s)?.actions.is_empty());
    Ok(())
}

#[test]
fn exhausted_advisory_search_preserves_settled_coverage() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    let po = b.po(&item, 1, 0);
    b.sale(&item, 1, 366);
    let mut s = b.build();
    s.calc_horizon_date = day(366);
    for d in 1..=366 {
        s.calendars[0].exceptions.insert(day(d), false);
    }
    let result = plan(&s)?;
    assert!(result.actions.is_empty());
    assert_eq!(result.peggings[0].supply, po);
    assert_eq!(result.requirements[0].covered_on_time_qty, Decimal::ONE);
    Ok(())
}

#[test]
fn restricted_purchase_leaves_stock_for_an_ordinary_job() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let motor = b.item("motor");
    b.buy(&pump, 0);
    b.buy(&motor, 0);
    let sale = b.sale(&pump, 1, 1);
    let job = b.work_order(&pump, 1, 2, 3, Some(1));
    b.hard_allocation(&job, &sale, 1);
    let retained = b.work_order_input(&job, &motor, 2, 2);
    let other = b.work_order(&pump, 1, 3, 4, Some(1));
    let ordinary = b.work_order_input(&other, &motor, 1, 3);
    let stock = b.free_stock(&motor, 2);
    let po = b.po(&motor, 2, 2);
    let mut s = b.build();
    s.display_horizon_date = day(1);
    s.calc_horizon_date = day(1);
    s.policies[1].safety_stock_qty = Decimal::ONE;
    s.policies[1].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[1].period_order_days = Some(1);

    let result = plan(&s)?;
    assert!(result.planned_orders.is_empty());
    for (input, supply, q) in [(&retained, &po, 2), (&ordinary, &stock, 1)] {
        let row = result.requirement(input).expect("job input");
        assert_eq!(
            result
                .pegs(row.id)
                .map(|p| (&p.supply, p.pegged_qty))
                .collect::<Vec<_>>(),
            [(supply, q.into())]
        );
    }

    // With the same material date but a late physical arrival, use stock.
    let receipt = s.supplies.last_mut().expect("motor purchase");
    receipt.revised_eta_date = Some(day(4));
    let late = plan(&s)?;
    let row = late.requirement(&retained).expect("retained input");
    assert_eq!(late.pegs(row.id).next().expect("motor peg").supply, stock);
    Ok(())
}

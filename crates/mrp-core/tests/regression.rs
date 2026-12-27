//! Pure planning regressions from section 5 of the MRP specification.
//!
//! Unless stated otherwise, all days are working days and goods processing takes zero days.

use mrp_core::{
    ActionMessage, ActionTarget, ActionType, DemandRef, EnabledSupply, ExtKey, LotSizingRule,
    OrderType, PeggingType, PlanError, PlannedOrder, PlanningMethod, PlanningResult,
    PlanningSnapshot, PoolNodeKey, Requirement, SafetyStockPolicy, SupplyRef, SupplyType,
    TriggerType,
    fixture::{SnapshotBuilder, day, normalize},
    plan,
};
use rust_decimal::Decimal;

use Availability::{Late, OnHand, OnTime, Unknown};

enum Availability {
    OnHand,
    OnTime(i32),
    Late(i32),
    Unknown,
}

#[track_caller]
fn assert_coverage<'a>(
    result: &'a PlanningResult,
    demand: &DemandRef,
    need: i32,
    quantity: i32,
    [on_time, late, uncovered]: [i32; 3],
    projected: Option<i32>,
    at_risk: bool,
) -> &'a Requirement {
    let Some(row) = result.requirement(demand) else {
        unreachable!("expected exactly one requirement for {demand:?}");
    };
    assert_eq!(row.need_date, day(need));
    assert_eq!(row.required_qty, Decimal::from(quantity));
    assert_eq!(row.covered_on_time_qty, Decimal::from(on_time));
    assert_eq!(row.covered_late_qty, Decimal::from(late));
    assert_eq!(row.uncovered_qty, Decimal::from(uncovered));
    assert_eq!(row.projected_coverage_date, projected.map(day));
    assert_eq!(row.at_risk, at_risk);
    row
}

#[track_caller]
fn assert_pegs(
    result: &PlanningResult,
    row: &Requirement,
    expected: &[(&SupplyRef, i32, Availability, Option<&ExtKey>)],
) {
    assert_eq!(result.pegs(row.id).count(), expected.len());
    for (peg, (supply, quantity, availability, allocation)) in result.pegs(row.id).zip(expected) {
        assert_eq!(&peg.supply, *supply);
        assert_eq!(peg.pegged_qty, Decimal::from(*quantity));
        assert_eq!(peg.allocation_line_id.as_ref(), *allocation);
        let pegging_type = if allocation.is_some() {
            PeggingType::Hard
        } else {
            PeggingType::Soft
        };
        assert_eq!(peg.pegging_type, pegging_type);
        let date = match availability {
            OnHand | Unknown => None,
            OnTime(d) | Late(d) => Some(day(*d)),
        };
        assert_eq!(peg.effective_avail_date, date);
        assert_eq!(peg.late, matches!(availability, Late(_)));
        assert_eq!(peg.supply_uncertain, matches!(availability, Unknown));
    }
}

#[track_caller]
fn assert_order(
    order: &PlannedOrder,
    node: &PoolNodeKey,
    order_type: OrderType,
    quantity: i32,
    [required, release, available, projected]: [i32; 4],
) -> SupplyRef {
    assert_eq!(&order.node, node);
    assert_eq!(order.order_type, order_type);
    assert_eq!(order.quantity, Decimal::from(quantity));
    assert_eq!(order.required_release_date, day(required));
    assert_eq!(order.release_date, day(release));
    assert_eq!(order.past_due, required < 0);
    assert_eq!(order.receipt_date, day(available));
    assert_eq!(order.available_date, day(available));
    assert_eq!(order.projected_available_date, Some(day(projected)));
    SupplyRef::Planned(order.id)
}

#[track_caller]
fn assert_action(
    message: &ActionMessage,
    code: ActionType,
    target: ActionTarget,
    qty: i32,
    scheduled: Option<i32>,
    suggested: Option<i32>,
) {
    assert_eq!(message.action_type, code);
    if code == ActionType::Cancel {
        assert_eq!(message.suggested_qty, Some(Decimal::ZERO));
    }
    assert_eq!(message.target, target);
    assert_eq!(message.scheduled_qty, Some(Decimal::from(qty)));
    assert_eq!(message.scheduled_date, scheduled.map(day));
    assert_eq!(message.suggested_date, suggested.map(day));
}

fn external_id(supply: &SupplyRef) -> ExtKey {
    let SupplyRef::External { id, .. } = supply else {
        unreachable!("expected an existing receipt, got {supply:?}");
    };
    id.clone()
}

/// 10 needed Day 2, existing PO 10 Day 4, earliest new PO Day 5.
#[test]
fn row_01_wait_for_the_earlier_receipt() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("motor");
    b.buy(&item, 5);
    let sale = b.sale(&item, 10, 2);
    let po = b.po(&item, 10, 4);

    let result = plan(&b.build())?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.actions.len(), 1);
    assert_action(
        &result.actions[0],
        ActionType::RescheduleIn,
        ActionTarget::PurchaseOrderLine(external_id(&po)),
        10,
        Some(4),
        Some(2),
    );
    let row = assert_coverage(&result, &sale, 2, 10, [0, 10, 0], Some(4), true);
    assert_pegs(&result, row, &[(&po, 10, Late(4), None)]);
    Ok(())
}

/// 10 needed Day 2, existing PO 4 Day 4 + PO 6 Day 30.
#[test]
fn row_02_two_late_orders_cover_the_balance() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("motor");
    b.buy(&item, 5);
    let sale = b.sale(&item, 10, 2);
    let early = b.po(&item, 4, 4);
    let distant = b.po(&item, 6, 30);

    let result = plan(&b.build())?;
    assert!(result.planned_orders.is_empty());
    let row = assert_coverage(&result, &sale, 2, 10, [0, 10, 0], Some(30), true);
    assert_pegs(
        &result,
        row,
        &[(&early, 4, Late(4), None), (&distant, 6, Late(30), None)],
    );
    assert_eq!(result.actions.len(), 2);
    for (i, po, q, d) in [(0, early, 4, 4), (1, distant, 6, 30)] {
        assert_action(
            &result.actions[i],
            ActionType::RescheduleIn,
            ActionTarget::PurchaseOrderLine(external_id(&po)),
            q,
            Some(d),
            Some(2),
        );
    }
    Ok(())
}

/// Needs 4 (Day 1) and 6 (Day 2), `min = 10`, earliest arrival Day 5.
#[test]
fn row_03_reuse_the_minimum_lot_and_explode_once() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("pump");
    let part = b.item("seal");
    let bom = b.bom(&item);
    b.component(&bom, &part, 2);
    b.make(&item, &bom, 5);
    b.buy(&part, 1);
    let stock = b.free_stock(&part, 20);
    let first = b.sale(&item, 4, 1);
    let second = b.sale(&item, 6, 2);
    let mut snapshot = b.build();
    snapshot.sources[0].min_order_qty = 10.into();

    let result = plan(&snapshot)?;
    assert_eq!(result.planned_orders.len(), 1);
    let order = &result.planned_orders[0];
    let job = assert_order(order, &item, OrderType::Work, 10, [-4, 0, 5, 5]);
    for (sale, qty, need) in [(first, 4, 1), (second, 6, 2)] {
        let row = assert_coverage(&result, &sale, need, qty, [0, qty, 0], Some(5), true);
        assert_pegs(&result, row, &[(&job, qty, Late(5), None)]);
    }
    // Two seals per pump for the entire ten-unit lot, all needed at release.
    assert_eq!(result.requirements.len(), 3);
    let input = DemandRef::PlannedWorkOrder(order.id);
    let row = assert_coverage(&result, &input, 0, 20, [20, 0, 0], Some(0), false);
    assert_eq!(row.node, part);
    assert_pegs(&result, row, &[(&stock, 20, OnHand, None)]);
    assert_eq!(result.actions.len(), 1);
    assert_action(
        &result.actions[0],
        ActionType::PastDueRelease,
        ActionTarget::PlannedOrder(order.id),
        10,
        Some(-4),
        Some(0),
    );
    Ok(())
}

/// 10 needed Day 2, existing PO 10 Day 30, earliest new PO Day 2.
#[test]
fn row_04_report_the_late_purchase() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("motor");
    b.buy(&item, 2);
    let po = b.po(&item, 10, 30);
    let sale = b.sale(&item, 10, 2);

    let result = plan(&b.build())?;
    assert!(result.planned_orders.is_empty());
    let row = assert_coverage(&result, &sale, 2, 10, [0, 10, 0], Some(30), true);
    assert_pegs(&result, row, &[(&po, 10, Late(30), None)]);
    assert_eq!(result.actions.len(), 1);
    assert_action(
        &result.actions[0],
        ActionType::RescheduleIn,
        ActionTarget::PurchaseOrderLine(external_id(&po)),
        10,
        Some(30),
        Some(2),
    );
    Ok(())
}

/// Shortage 12 with `min = 6, max = 10, mult = 2`; then `min = 0, max = 1, mult = 2`.
#[test]
fn row_05_split_feasible_lots_and_reject_impossible_bounds() -> Result<(), PlanError> {
    let motor_shortage = || {
        let mut b = SnapshotBuilder::default();
        let item = b.item("motor");
        let source = b.buy(&item, 2);
        let sale = b.sale(&item, 12, 5);
        (b, item, source, sale)
    };
    let (b, item, _, sale) = motor_shortage();
    let mut snapshot = b.build();
    snapshot.sources[0].min_order_qty = 6.into();
    snapshot.sources[0].max_order_qty = Some(10.into());
    snapshot.sources[0].order_multiple = Some(2.into());

    let result = plan(&snapshot)?;
    assert!(result.actions.is_empty());
    assert_eq!(result.planned_orders.len(), 2);
    let [first, second] = [0, 1].map(|i| {
        let order = &result.planned_orders[i];
        assert_eq!(order.split_index, [1, 2][i]);
        assert_order(order, &item, OrderType::Purchase, 6, [3, 3, 5, 5])
    });
    assert_ne!(first, second);
    let row = assert_coverage(&result, &sale, 5, 12, [12, 0, 0], Some(5), false);
    assert_pegs(
        &result,
        row,
        &[(&first, 6, OnTime(5), None), (&second, 6, OnTime(5), None)],
    );

    // Bearings sort before motors. Netting them first would exceed the 10,000-lot limit.
    let (mut b, _, source, _) = motor_shortage();
    let bearing = b.item("bearing");
    b.buy(&bearing, 2);
    b.sale(&bearing, 10_001, 5);
    let mut snapshot = b.build();
    snapshot.sources[1].max_order_qty = Some(1.into());
    snapshot.sources[0].min_order_qty = Decimal::ZERO;
    snapshot.sources[0].max_order_qty = Some(1.into());
    snapshot.sources[0].order_multiple = Some(2.into());
    // The invalid route must fail even when no shortage would trigger lot splitting.
    let mut idle = snapshot.clone();
    idle.demands.clear();
    for invalid in [&snapshot, &idle] {
        let Err(error) = plan(invalid) else {
            unreachable!("a multiple of two cannot fit a positive lot below two");
        };
        assert!(error.is_infeasible_lot());
        assert_eq!(error.item_source_id(), Some(&source));
    }
    Ok(())
}

/// Day 0 open; 5-day WO requested Day 2; component arrives Day 3.
#[test]
fn row_06_delay_completion_from_the_attainable_release() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("pump");
    let part = b.item("motor");
    let bom = b.bom(&item);
    b.component(&bom, &part, 1);
    b.make(&item, &bom, 5);
    b.buy(&part, 10);
    let sale = b.sale(&item, 1, 2);
    let po = b.po(&part, 1, 3);
    let mut snapshot = b.build();

    // Day 2 minus five run days is Day -3. The five days can start only
    // when the motor is available, on Day 3 or on Day 0 in the second run.
    for (arrival, completion) in [(3, 8), (0, 5)] {
        snapshot.supplies[0].fixed_receipt_date = Some(day(arrival));
        snapshot.supplies[0].available_date = Some(day(arrival));
        let result = plan(&snapshot)?;
        assert_eq!(result.planned_orders.len(), 1);
        let order = &result.planned_orders[0];
        let job = assert_order(order, &item, OrderType::Work, 1, [-3, 0, 5, completion]);
        let row = assert_coverage(&result, &sale, 2, 1, [0, 1, 0], Some(completion), true);
        assert_pegs(&result, row, &[(&job, 1, Late(completion), None)]);

        let input = DemandRef::PlannedWorkOrder(order.id);
        let target = ActionTarget::PlannedOrder(order.id);
        assert_action(
            &result.actions[0],
            ActionType::PastDueRelease,
            target.clone(),
            1,
            Some(-3),
            Some(0),
        );
        if arrival == 3 {
            let row = assert_coverage(&result, &input, 0, 1, [0, 1, 0], Some(3), true);
            assert_pegs(&result, row, &[(&po, 1, Late(3), None)]);
            assert_eq!(result.actions.len(), 3);
            assert_action(
                &result.actions[1],
                ActionType::LateComponent,
                target,
                1,
                Some(5),
                Some(8),
            );
            assert_action(
                &result.actions[2],
                ActionType::RescheduleIn,
                ActionTarget::PurchaseOrderLine(external_id(&po)),
                1,
                Some(3),
                Some(0),
            );
        } else {
            let row = assert_coverage(&result, &input, 0, 1, [1, 0, 0], Some(0), false);
            assert_pegs(&result, row, &[(&po, 1, OnTime(0), None)]);
            assert_eq!(result.actions.len(), 1);
        }
    }
    Ok(())
}

/// 10 needed: 4 on-hand + 6 pegged to WO that turns uncertain during propagation.
#[test]
fn row_07_uncertain_job_keeps_its_peg_without_coverage() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("pump");
    let part = b.item("motor");
    b.buy(&item, 10);
    let sale = b.sale(&item, 10, 3);
    let stock = b.free_stock(&item, 4);
    let job = b.work_order(&item, 6, 0, 2, Some(2));
    let input = b.work_order_input(&job, &part, 6, 0);
    let mut snapshot = b.build();
    snapshot.policies[1].planning_method = PlanningMethod::None;

    let result = plan(&snapshot)?;
    assert!(result.planned_orders.is_empty());
    let missing = assert_coverage(&result, &input, 0, 6, [0, 0, 6], None, true);
    assert_pegs(&result, missing, &[]);
    let row = assert_coverage(&result, &sale, 3, 10, [4, 0, 6], None, true);
    assert_pegs(
        &result,
        row,
        &[(&stock, 4, OnHand, None), (&job, 6, Unknown, None)],
    );
    let total = result
        .pegs(row.id)
        .try_fold(Decimal::ZERO, |sum, peg| sum.checked_add(peg.pegged_qty));
    assert_eq!(total, Some(Decimal::TEN));
    assert_eq!(result.actions.len(), 2);
    assert_action(
        &result.actions[0],
        ActionType::Shortage,
        ActionTarget::Requirement(missing.id),
        6,
        Some(0),
        None,
    );
    assert_action(
        &result.actions[1],
        ActionType::LateComponent,
        ActionTarget::WorkOrder(external_id(&job)),
        6,
        Some(2),
        None,
    );
    Ok(())
}

/// 10 needed: 4 on-hand + 6 unreserved overdue PO (no ETA) vs. 6 hard-locked inspection stock.
#[test]
fn row_08_overdue_receipts_cover_and_inspection_locks_stay() -> Result<(), PlanError> {
    let setup = || {
        let mut b = SnapshotBuilder::default();
        let item = b.item("motor");
        b.buy(&item, 5);
        let sale = b.sale(&item, 10, 2);
        let stock = b.free_stock(&item, 4);
        (b, item, sale, stock)
    };

    let (mut b, item, sale, stock) = setup();
    let overdue = b.po(&item, 6, -1);
    let result = plan(&b.build())?;
    assert!(result.planned_orders.is_empty());
    let row = assert_coverage(&result, &sale, 2, 10, [10, 0, 0], Some(0), false);
    assert_pegs(
        &result,
        row,
        &[(&stock, 4, OnHand, None), (&overdue, 6, OnTime(0), None)],
    );
    assert_eq!(result.actions.len(), 2);
    for (message, code, scheduled, suggested) in [
        (&result.actions[0], ActionType::LateComponent, None, 0),
        (&result.actions[1], ActionType::RescheduleOut, Some(-1), 2),
    ] {
        let target = ActionTarget::PurchaseOrderLine(external_id(&overdue));
        assert_action(message, code, target, 6, scheduled, Some(suggested));
    }

    let (mut b, item, sale, stock) = setup();
    let inspection = b.blocked_inventory(&item, 6);
    let lock = b.hard_allocation(&inspection, &sale, 6);
    let result = plan(&b.build())?;
    assert!(result.planned_orders.is_empty());
    let row = assert_coverage(&result, &sale, 2, 10, [4, 0, 6], None, true);
    assert_pegs(
        &result,
        row,
        &[
            (&inspection, 6, Unknown, Some(&lock)),
            (&stock, 4, OnHand, None),
        ],
    );
    assert_eq!(result.actions.len(), 1);
    assert_action(
        &result.actions[0],
        ActionType::BlockedAllocation,
        ActionTarget::Requirement(row.id),
        6,
        None,
        None,
    );
    Ok(())
}

/// Historical A → B → C jobs while current A and B are purchased.
#[test]
fn row_10_follow_historical_jobs_and_detect_actual_cycles() -> Result<(), PlanError> {
    // All current routes buy, so the item keys alone determine the node order.
    for [a, b, c] in [
        ["a", "b", "c"],
        ["a", "c", "b"],
        ["b", "a", "c"],
        ["b", "c", "a"],
        ["c", "a", "b"],
        ["c", "b", "a"],
    ] {
        let mut builder = SnapshotBuilder::default();
        let a = builder.item(a);
        let b = builder.item(b);
        let c = builder.item(c);
        for node in [&a, &b, &c] {
            builder.buy(node, 20);
        }
        let job_a = builder.work_order(&a, 3, 2, 5, Some(3));
        let job_b = builder.work_order(&b, 7, 0, 2, Some(2));
        let need_b = builder.work_order_input(&job_a, &b, 3, 2);
        let need_c = builder.work_order_input(&job_b, &c, 7, 0);
        let po = builder.po(&c, 7, 4);
        let sale_a = builder.sale(&a, 3, 5);
        let sale_b = builder.sale(&b, 4, 2);

        // C arrives on Day 4. B takes two more days and A another three.
        let result = plan(&builder.build())?;
        assert!(result.planned_orders.is_empty());
        assert_eq!(result.requirements.len(), 4);
        for (demand, supply, qty, need, arrival) in [
            (need_c, &po, 7, 0, 4),
            (need_b, &job_b, 3, 2, 6),
            (sale_b, &job_b, 4, 2, 6),
            (sale_a, &job_a, 3, 5, 9),
        ] {
            let row = assert_coverage(
                &result,
                &demand,
                need,
                qty,
                [0, qty, 0],
                Some(arrival),
                true,
            );
            assert_pegs(&result, row, &[(supply, qty, Late(arrival), None)]);
        }
        assert_eq!(result.actions.len(), 5);
        assert_action(
            &result.actions[0],
            ActionType::LateComponent,
            ActionTarget::WorkOrder(external_id(&job_a)),
            3,
            Some(5),
            Some(9),
        );
        assert_action(
            &result.actions[1],
            ActionType::LateComponent,
            ActionTarget::WorkOrder(external_id(&job_b)),
            7,
            Some(2),
            Some(6),
        );
        assert_action(
            &result.actions[2],
            ActionType::RescheduleIn,
            ActionTarget::PurchaseOrderLine(external_id(&po)),
            7,
            Some(4),
            Some(0),
        );
        assert_action(
            &result.actions[3],
            ActionType::RescheduleIn,
            ActionTarget::WorkOrder(external_id(&job_a)),
            3,
            Some(9),
            Some(5),
        );
        assert_action(
            &result.actions[4],
            ActionType::RescheduleIn,
            ActionTarget::WorkOrder(external_id(&job_b)),
            7,
            Some(6),
            Some(2),
        );
    }

    // Each job now consumes one unit from the other and supplies one customer.
    for [a, b] in [["a", "b"], ["b", "a"]] {
        let mut builder = SnapshotBuilder::default();
        let a = builder.item(a);
        let b = builder.item(b);
        builder.buy(&a, 20);
        builder.buy(&b, 20);
        let job_a = builder.work_order(&a, 2, 0, 3, Some(3));
        let job_b = builder.work_order(&b, 2, 0, 2, Some(2));
        let need_b = builder.work_order_input(&job_a, &b, 1, 0);
        let need_a = builder.work_order_input(&job_b, &a, 1, 0);
        let sale_a = builder.sale(&a, 1, 3);
        let sale_b = builder.sale(&b, 1, 2);

        let result = plan(&builder.build())?;
        assert!(result.planned_orders.is_empty());
        assert_eq!(result.requirements.len(), 4);
        for (demand, supply, need) in [
            (need_a, &job_a, 0),
            (need_b, &job_b, 0),
            (sale_a, &job_a, 3),
            (sale_b, &job_b, 2),
        ] {
            let row = assert_coverage(&result, &demand, need, 1, [0, 0, 1], None, true);
            assert_pegs(&result, row, &[(supply, 1, Unknown, None)]);
        }
        assert_eq!(result.actions.len(), 2);
        assert_action(
            &result.actions[0],
            ActionType::DependencyCycle,
            ActionTarget::WorkOrder(external_id(&job_a)),
            2,
            Some(3),
            None,
        );
        assert_action(
            &result.actions[1],
            ActionType::LateComponent,
            ActionTarget::WorkOrder(external_id(&job_b)),
            2,
            Some(2),
            None,
        );
    }
    Ok(())
}

/// Two SOs (4 & 6) share one delayed WO batch of 10; third SO uses unrelated stock.
#[test]
fn row_11_only_customers_of_the_delayed_batch_are_at_risk() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("pump");
    let part = b.item("motor");
    let other = b.item("filter");
    for node in [&item, &part, &other] {
        b.buy(node, 20);
    }
    let job = b.work_order(&item, 10, 1, 4, Some(3));
    let input = b.work_order_input(&job, &part, 10, 1);
    let po = b.po(&part, 10, 6);
    let first = b.sale(&item, 4, 4);
    let second = b.sale(&item, 6, 5);
    let third = b.sale(&other, 1, 4);
    let stock = b.free_stock(&other, 1);

    let result = plan(&b.build())?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.requirements.len(), 4);
    let motors = assert_coverage(&result, &input, 1, 10, [0, 10, 0], Some(6), true);
    assert_pegs(&result, motors, &[(&po, 10, Late(6), None)]);
    // One three-day run starts when all ten motors arrive on Day 6.
    for (sale, qty, need) in [(first, 4, 4), (second, 6, 5)] {
        let row = assert_coverage(&result, &sale, need, qty, [0, qty, 0], Some(9), true);
        assert_pegs(&result, row, &[(&job, qty, Late(9), None)]);
    }
    let row = assert_coverage(&result, &third, 4, 1, [1, 0, 0], Some(0), false);
    assert_pegs(&result, row, &[(&stock, 1, OnHand, None)]);
    assert_eq!(result.actions.len(), 3);
    assert_action(
        &result.actions[0],
        ActionType::LateComponent,
        ActionTarget::WorkOrder(external_id(&job)),
        10,
        Some(4),
        Some(9),
    );
    assert_action(
        &result.actions[1],
        ActionType::RescheduleIn,
        ActionTarget::PurchaseOrderLine(external_id(&po)),
        10,
        Some(6),
        Some(1),
    );
    assert_action(
        &result.actions[2],
        ActionType::RescheduleIn,
        ActionTarget::WorkOrder(external_id(&job)),
        10,
        Some(9),
        Some(4),
    );
    Ok(())
}

/// Transfer split: 35 in transit (Day 3) + 40 awaiting dispatch (delayed to Day 9).
#[test]
fn row_12_only_undispatched_units_inherit_the_origin_delay() -> Result<(), PlanError> {
    let split_transfer = || {
        let mut b = SnapshotBuilder::default();
        let daily = b.calendar(127);
        let site = b.site(&daily);
        let origin = b.item_at("motor", &site);
        let dest = b.item("motor");
        b.buy(&origin, 20);
        b.transfer(&dest, &site, 3);
        let transit = b.transfer_in_transit("line", &dest, &site, 35, 3);
        let (waiting, dispatch) = b.transfer_awaiting_dispatch("line", &dest, &site, 40, 1, 4);
        let po = b.po(&origin, 40, 6);
        (b, dest, transit, waiting, dispatch, po)
    };

    let (mut b, dest, transit, waiting, dispatch, po) = split_transfer();
    let first = b.sale(&dest, 35, 3);
    let second = b.sale(&dest, 40, 4);

    // Dispatch slips from Day 1 to Day 6. Three days in transit give Day 9.
    let result = plan(&b.build())?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.requirements.len(), 3);
    let row = assert_coverage(&result, &dispatch, 1, 40, [0, 40, 0], Some(6), true);
    assert_pegs(&result, row, &[(&po, 40, Late(6), None)]);
    let row = assert_coverage(&result, &first, 3, 35, [35, 0, 0], Some(3), false);
    assert_pegs(&result, row, &[(&transit, 35, OnTime(3), None)]);
    let row = assert_coverage(&result, &second, 4, 40, [0, 40, 0], Some(9), true);
    assert_pegs(&result, row, &[(&waiting, 40, Late(9), None)]);
    let target = ActionTarget::TransferAwaitingDispatch(external_id(&waiting));
    assert_eq!(result.actions.len(), 3);
    assert_action(
        &result.actions[0],
        ActionType::LateComponent,
        target.clone(),
        40,
        Some(4),
        Some(9),
    );
    assert_action(
        &result.actions[1],
        ActionType::RescheduleIn,
        ActionTarget::PurchaseOrderLine(external_id(&po)),
        40,
        Some(6),
        Some(1),
    );
    assert_action(
        &result.actions[2],
        ActionType::RescheduleIn,
        ActionTarget::TransferAwaitingDispatch(external_id(&waiting)),
        40,
        Some(9),
        Some(4),
    );

    // A single 50-unit reservation takes all 35 dispatched units and 15 of the 40.
    let (mut b, dest, transit, waiting, dispatch, po) = split_transfer();
    let sale = b.sale(&dest, 50, 4);
    let lock = b.hard_allocation(&transit, &sale, 35);
    b.hard_allocation_portion(&lock, &waiting, &sale, 15);

    let result = plan(&b.build())?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.requirements.len(), 2);
    let row = assert_coverage(&result, &dispatch, 1, 40, [0, 40, 0], Some(6), true);
    assert_pegs(&result, row, &[(&po, 40, Late(6), None)]);
    let row = assert_coverage(&result, &sale, 4, 50, [35, 15, 0], Some(9), true);
    assert_pegs(
        &result,
        row,
        &[
            (&transit, 35, OnTime(3), Some(&lock)),
            (&waiting, 15, Late(9), Some(&lock)),
        ],
    );
    assert_eq!(result.actions.len(), 4);
    assert_action(
        &result.actions[0],
        ActionType::DecreaseQty,
        target.clone(),
        40,
        Some(4),
        None,
    );
    assert_eq!(result.actions[0].suggested_qty, Some(15.into()));
    assert_action(
        &result.actions[1],
        ActionType::LateComponent,
        target,
        40,
        Some(4),
        Some(9),
    );
    assert_action(
        &result.actions[2],
        ActionType::RescheduleIn,
        ActionTarget::PurchaseOrderLine(external_id(&po)),
        40,
        Some(6),
        Some(1),
    );
    assert_action(
        &result.actions[3],
        ActionType::RescheduleIn,
        ActionTarget::TransferAwaitingDispatch(external_id(&waiting)),
        40,
        Some(9),
        Some(4),
    );
    Ok(())
}

/// ETO job (`requires_engineering_def = true`) with 6 covered by committed job, 4 missing.
#[test]
fn row_15_hold_the_uncovered_balance_without_exploding_the_generic_bom() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("custom-pump");
    let part = b.item("motor");
    let generic = b.bom(&item);
    b.component(&generic, &part, 2);
    b.make(&item, &generic, 3);
    b.buy(&part, 1);
    let job = b.work_order(&item, 6, 0, 3, Some(3));
    let sale = b.sale(&item, 10, 5);
    let mut snapshot = b.build();
    snapshot.policies[0].requires_engineering_def = true;

    let result = plan(&snapshot)?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.requirements.len(), 1);
    let row = assert_coverage(&result, &sale, 5, 10, [6, 0, 4], None, true);
    assert_pegs(&result, row, &[(&job, 6, OnTime(3), None)]);
    assert_eq!(result.actions.len(), 2);
    assert_action(
        &result.actions[0],
        ActionType::EngineeringHold,
        ActionTarget::Requirement(row.id),
        4,
        Some(5),
        None,
    );
    assert_action(
        &result.actions[1],
        ActionType::RescheduleOut,
        ActionTarget::WorkOrder(external_id(&job)),
        6,
        Some(3),
        Some(5),
    );
    Ok(())
}

// Every Phase 2 scenario has full dated coverage, including late receipts.
#[track_caller]
fn plan_in_both_orders(snapshot: &PlanningSnapshot) -> Result<PlanningResult, PlanError> {
    let result = plan(snapshot)?;
    let mut reversed = snapshot.clone();
    reversed.calendars.reverse();
    reversed.policies.reverse();
    reversed.sources.reverse();
    reversed.opening_stock.reverse();
    reversed.demands.reverse();
    reversed.supplies.reverse();
    assert_ne!(&reversed, snapshot, "expected a change in input order");
    let replay = plan(&reversed)?;
    assert_eq!(normalize(&replay), normalize(&result));
    assert_eq!(replay, result);

    for row in &result.requirements {
        let pegged: Decimal = result.pegs(row.id).map(|p| p.pegged_qty).sum();
        assert_eq!(pegged, row.required_qty);
        assert_eq!(row.covered_on_time_qty + row.covered_late_qty, pegged);
        assert!(row.uncovered_qty.is_zero());
    }
    Ok(result)
}

fn assert_lots_fully_used(result: &PlanningResult) {
    for order in &result.planned_orders {
        let pegged: Decimal = result
            .peggings
            .iter()
            .filter(|peg| peg.supply == SupplyRef::Planned(order.id))
            .map(|peg| peg.pegged_qty)
            .sum();
        assert_eq!(pegged, order.quantity);
    }
}

#[test]
fn row_18_foq_reuses_the_second_fixed_lot() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 0);
    let first = b.sale(&item, 13, 3);
    let second = b.sale(&item, 7, 4);
    let mut snapshot = b.build();
    snapshot.policies[0].lot_sizing_rule = LotSizingRule::Foq;
    snapshot.policies[0].fixed_order_qty = Some(Decimal::TEN);

    let result = plan_in_both_orders(&snapshot)?;
    assert_eq!(result.planned_orders.len(), 2);
    let a = assert_order(
        &result.planned_orders[0],
        &item,
        OrderType::Purchase,
        10,
        [3; 4],
    );
    let b = assert_order(
        &result.planned_orders[1],
        &item,
        OrderType::Purchase,
        10,
        [3; 4],
    );
    let row = assert_coverage(&result, &first, 3, 13, [13, 0, 0], Some(3), false);
    assert_pegs(
        &result,
        row,
        &[(&a, 10, OnTime(3), None), (&b, 3, OnTime(3), None)],
    );
    let row = assert_coverage(&result, &second, 4, 7, [7, 0, 0], Some(3), false);
    assert_pegs(&result, row, &[(&b, 7, OnTime(3), None)]);
    assert_lots_fully_used(&result);
    assert!(result.actions.is_empty());
    Ok(())
}

#[test]
fn row_19_poq_limits_the_peak_to_the_total_shortage() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 0);
    let first = b.sale(&item, 8, 1);
    let second = b.sale(&item, 6, 2);
    let later = b.sale(&item, 4, 4);
    let po = b.po(&item, 10, 3);
    let mut snapshot = b.build();
    // Measure the peak before the day 3 purchase.
    snapshot.open_order_tolerance_days = 0;
    snapshot.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    snapshot.policies[0].period_order_days = Some(3);

    let result = plan_in_both_orders(&snapshot)?;
    assert_eq!(result.planned_orders.len(), 1);
    let lot = assert_order(
        &result.planned_orders[0],
        &item,
        OrderType::Purchase,
        8,
        [1; 4],
    );
    let row = assert_coverage(&result, &first, 1, 8, [8, 0, 0], Some(1), false);
    assert_pegs(&result, row, &[(&lot, 8, OnTime(1), None)]);
    let row = assert_coverage(&result, &second, 2, 6, [0, 6, 0], Some(3), true);
    assert_pegs(&result, row, &[(&po, 6, Late(3), None)]);
    assert_lots_fully_used(&result);
    let row = assert_coverage(&result, &later, 4, 4, [4, 0, 0], Some(3), false);
    assert_pegs(&result, row, &[(&po, 4, OnTime(3), None)]);
    assert_eq!(result.actions.len(), 1);
    assert_action(
        &result.actions[0],
        ActionType::RescheduleIn,
        ActionTarget::PurchaseOrderLine(external_id(&po)),
        10,
        Some(3),
        Some(2),
    );
    Ok(())
}

#[test]
fn row_20_sale_consumes_forecast_backward_then_forward() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 0);
    let early = b.forecast(&item, 5, 2);
    let near = b.forecast(&item, 4, 4);
    let later = b.forecast(&item, 6, 6);
    let sale = b.sale(&item, 10, 5);
    let mut snapshot = b.build();
    snapshot.policies[0].forecast_consume_back_days = 3;
    snapshot.policies[0].forecast_consume_fwd_days = 1;

    let result = plan_in_both_orders(&snapshot)?;
    assert_eq!(result.requirements.len(), 2);
    assert!(result.requirement(&early).is_none());
    assert!(result.requirement(&near).is_none());
    assert_eq!(result.planned_orders.len(), 2);
    for (order, demand, date, qty) in [
        (&result.planned_orders[0], &sale, 5, 10),
        (&result.planned_orders[1], &later, 6, 5),
    ] {
        let lot = assert_order(order, &item, OrderType::Purchase, qty, [date; 4]);
        let row = assert_coverage(&result, demand, date, qty, [qty, 0, 0], Some(date), false);
        assert_pegs(&result, row, &[(&lot, qty, OnTime(date), None)]);
    }
    assert_lots_fully_used(&result);
    Ok(())
}

#[test]
fn row_21_fulfilled_sale_consumes_only_common_forecast() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let common = b.item("gear");
    b.buy(&common, 0);
    let project = PoolNodeKey {
        demand_pool_id: ExtKey("project".into()),
        ..common.clone()
    };
    let shipped = b.sale(&common, 0, -1);
    let forecast = b.forecast(&common, 10, 1);
    let sale = b.sale(&project, 3, 1);
    let mut snapshot = b.build();
    snapshot.demands[0].fulfilled_qty = 4.into();
    snapshot.policies[0].forecast_consume_fwd_days = 2;

    let result = plan_in_both_orders(&snapshot)?;
    assert_eq!(result.requirements.len(), 2);
    assert!(result.requirement(&shipped).is_none());
    assert_eq!(result.planned_orders.len(), 2);
    for (node, demand, qty) in [(&common, &forecast, 6), (&project, &sale, 3)] {
        let row = assert_coverage(&result, demand, 1, qty, [qty, 0, 0], Some(1), false);
        assert_eq!(&row.node, node);
        let Some(order) = result.planned_orders_for_node(node).next() else {
            unreachable!("expected a purchase for {node:?}");
        };
        let lot = assert_order(order, node, OrderType::Purchase, qty, [1; 4]);
        assert_pegs(&result, row, &[(&lot, qty, OnTime(1), None)]);
    }
    assert_lots_fully_used(&result);
    Ok(())
}

#[test]
fn row_22_rop_at_the_point_orders_one_fixed_lot_once() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 2);
    let stock = b.free_stock(&item, 8);
    b.po(&item, 1, 1);
    b.po(&item, 3, 3);
    let due = b.sale(&item, 2, 0);
    let mut snapshot = b.build();
    let policy = &mut snapshot.policies[0];
    policy.planning_method = PlanningMethod::Rop;
    policy.reorder_point_qty = Some(Decimal::TEN);
    policy.lot_sizing_rule = LotSizingRule::Foq;
    policy.fixed_order_qty = Some(6.into());

    let result = plan_in_both_orders(&snapshot)?;
    assert_eq!(result.planned_orders.len(), 1);
    let order = &result.planned_orders[0];
    assert_eq!(order.trigger_type, TriggerType::RopTrigger);
    assert_order(order, &item, OrderType::Purchase, 6, [0, 0, 2, 2]);
    assert_eq!(result.requirements.len(), 1);
    let row = assert_coverage(&result, &due, 0, 2, [2, 0, 0], Some(0), false);
    assert_pegs(&result, row, &[(&stock, 2, OnHand, None)]);
    let assigned: Decimal = result.peggings.iter().map(|p| p.pegged_qty).sum();
    assert_eq!(assigned, row.required_qty);
    // A1 protects stock up to the order level of 16 (10 + 6).
    for message in result.actions.iter().filter(|m| m.node == item) {
        assert!(
            !matches!(
                message.action_type,
                ActionType::ExcessWithinHorizon | ActionType::Cancel | ActionType::DecreaseQty
            ),
            "{message:?}"
        );
    }

    // IP 11 is above the point. Back at IP 10, firming adds six open units.
    snapshot.opening_stock[0].free_qty = 9.into();
    assert!(plan_in_both_orders(&snapshot)?.planned_orders.is_empty());
    snapshot.opening_stock[0].free_qty = 8.into();
    let mut firm = SnapshotBuilder::default();
    firm.firm_planned_order(&item, order.quantity, 2, OrderType::Purchase);
    snapshot.supplies.extend(firm.build().supplies);
    assert!(plan_in_both_orders(&snapshot)?.planned_orders.is_empty());
    Ok(())
}

#[test]
fn row_23_rop_min_max_preserves_late_coverage_without_a_second_refill() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 4);
    let po = b.po(&item, 10, 3);
    let due = b.sale(&item, 3, 0);
    let future = b.sale(&item, 25, 1);
    let mut snapshot = b.build();
    let policy = &mut snapshot.policies[0];
    policy.planning_method = PlanningMethod::Rop;
    policy.reorder_point_qty = Some(Decimal::TEN);
    policy.lot_sizing_rule = LotSizingRule::MinMax;
    policy.max_stock_qty = Some(25.into());
    policy.safety_stock_qty = 9.into();

    // IP is 10 - 3 = 7 before assigning the future need.
    let result = plan_in_both_orders(&snapshot)?;
    assert_eq!(result.planned_orders.len(), 1);
    let order = &result.planned_orders[0];
    assert_eq!(order.trigger_type, TriggerType::RopTrigger);
    let refill = assert_order(order, &item, OrderType::Purchase, 18, [0, 0, 4, 4]);
    assert_eq!(result.requirements.len(), 2);
    let row = assert_coverage(&result, &due, 0, 3, [0, 3, 0], Some(4), true);
    assert_pegs(&result, row, &[(&refill, 3, Late(4), None)]);
    let row = assert_coverage(&result, &future, 1, 25, [0, 25, 0], Some(4), true);
    assert_pegs(
        &result,
        row,
        &[(&refill, 15, Late(4), None), (&po, 10, Late(3), None)],
    );
    assert_lots_fully_used(&result);
    Ok(())
}

fn safety_stock_scenario(policy: SafetyStockPolicy) -> Result<PlanningResult, PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 2);
    let stock = b.free_stock(&item, 10);
    let sale = b.sale(&item, 8, 0);
    let mut snapshot = b.build();
    snapshot.policies[0].safety_stock_qty = 5.into();
    snapshot.policies[0].safety_stock_policy = policy;
    // Split the ten free units across two bins to exercise input ordering.
    snapshot.opening_stock[0].free_qty = 6.into();
    let mut bin = snapshot.opening_stock[0].clone();
    bin.free_qty = 4.into();
    snapshot.opening_stock.push(bin);

    let result = plan_in_both_orders(&snapshot)?;
    assert_eq!(result.requirements.len(), 1);
    let row = assert_coverage(&result, &sale, 0, 8, [8, 0, 0], Some(0), false);
    assert_pegs(&result, row, &[(&stock, 8, OnHand, None)]);
    assert_eq!(result.planned_orders.len(), 1);
    let refill = &result.planned_orders[0];
    assert_eq!(refill.trigger_type, TriggerType::SafetyStockRefill);
    assert_order(refill, &item, OrderType::Purchase, 3, [0, 0, 2, 2]);
    let assigned: Decimal = result.peggings.iter().map(|p| p.pegged_qty).sum();
    assert_eq!(assigned, row.required_qty);
    assert_eq!(
        Decimal::TEN - assigned + refill.quantity,
        snapshot.policies[0].safety_stock_qty
    );

    let mut firm = SnapshotBuilder::default();
    firm.firm_planned_order(&item, 3, 2, OrderType::Purchase);
    snapshot.supplies.extend(firm.build().supplies);
    let pending = plan_in_both_orders(&snapshot)?;
    assert!(pending.planned_orders.is_empty());
    assert!(
        pending
            .actions_by_type(ActionType::Shortage)
            .eq(result.actions_by_type(ActionType::Shortage))
    );
    Ok(result)
}

#[test]
fn row_24_soft_safety_stock_refills_once_without_a_shortage() -> Result<(), PlanError> {
    let result = safety_stock_scenario(SafetyStockPolicy::Soft)?;
    assert!(result.actions.is_empty());
    Ok(())
}

#[test]
fn row_25_hard_safety_stock_reports_the_breach_and_recovery_separately() -> Result<(), PlanError> {
    let result = safety_stock_scenario(SafetyStockPolicy::Hard)?;
    assert_eq!(result.actions.len(), 1);
    let breach = &result.actions[0];
    assert_eq!(breach.node, result.requirements[0].node);
    assert_action(
        breach,
        ActionType::Shortage,
        ActionTarget::ItemSitePool,
        3,
        Some(0),
        Some(2),
    );
    Ok(())
}

#[test]
fn job_uses_safety_stock_before_a_delayed_purchase() -> Result<(), PlanError> {
    delayed_purchase(4)
}

#[test]
fn job_without_safety_stock_waits_for_parts() -> Result<(), PlanError> {
    delayed_purchase(0)
}

fn delayed_purchase(opening: i32) -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let part = b.item("gear");
    let pump = b.item("pump");
    b.buy(&part, 15);
    b.buy(&pump, 1);
    b.sale(&pump, 1, 11);
    let stock = b.free_stock(&part, opening);
    b.po(&part, 4, 15);
    let job = b.work_order(&pump, 1, 10, 11, Some(1));
    let input = b.work_order_input(&job, &part, 4, 10);
    let mut snapshot = b.build();
    snapshot.supplies[0].mrp_dates = Some(mrp_core::MrpDates {
        start: day(-5),
        due: day(10),
    });
    snapshot.policies[0].safety_stock_qty = 4.into();
    let result = plan_in_both_orders(&snapshot)?;
    if opening == 4 {
        let row = assert_coverage(&result, &input, 10, 4, [4, 0, 0], Some(0), false);
        assert_pegs(&result, row, &[(&stock, 4, OnHand, None)]);
        assert!(result.planned_orders.is_empty());
        assert!(result.actions.is_empty());
    } else {
        assert_coverage(&result, &input, 10, 4, [0, 4, 0], Some(15), true);
        assert_eq!(
            result
                .actions_by_type(ActionType::RescheduleIn)
                .filter(|a| a.node == part)
                .count(),
            1,
            "{:?}",
            result.actions
        );
    }
    Ok(())
}

fn friday_vendor_purchase(
    scheduled: i32,
    need: i32,
    processing: u32,
    available: i32,
) -> Result<(PlanningResult, SupplyRef), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 12);
    let po = b.po(&item, 10, scheduled);
    b.sale(&item, 10, need);
    let fridays = b.calendar(0b001_0000);
    let mut s = b.build();
    s.sources[0].vendor_calendar_id = Some(fridays);
    s.policies[0].gr_processing_days = processing;
    s.supplies[0].gr_processing_days = processing;
    s.supplies[0].available_date = Some(day(available));
    Ok((plan_in_both_orders(&s)?, po))
}

#[test]
fn row_26_friday_vendor_can_bring_a_late_purchase_forward_even_if_still_late()
-> Result<(), PlanError> {
    for (need, processing, available) in [(1, 0, 11), (4, 1, 12)] {
        let (result, po) = friday_vendor_purchase(11, need, processing, available)?;
        assert_eq!(result.actions.len(), 1);
        assert_action(
            &result.actions[0],
            ActionType::RescheduleIn,
            ActionTarget::PurchaseOrderLine(external_id(&po)),
            10,
            Some(11),
            Some(4),
        );
    }
    Ok(())
}

#[test]
fn row_26_purchase_moves_to_a_day_both_vendor_and_site_work() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 12);
    let po = b.po(&item, 10, 8);
    b.sale(&item, 10, 7);
    let weekdays = b.calendar(0b001_1111);
    let mut s = b.build();
    s.sources[0].vendor_calendar_id = Some(weekdays);
    s.calendars[0].exceptions.insert(day(4), false);
    // Monday demand needs one day of processing. The site is closed Friday
    // and the vendor is closed all weekend, so receive on Thursday.
    s.policies[0].gr_processing_days = 1;
    s.supplies[0].gr_processing_days = 1;
    s.supplies[0].available_date = Some(day(9));
    let result = plan_in_both_orders(&s)?;
    assert_eq!(result.actions.len(), 1);
    assert_action(
        &result.actions[0],
        ActionType::RescheduleIn,
        ActionTarget::PurchaseOrderLine(external_id(&po)),
        10,
        Some(8),
        Some(3),
    );
    Ok(())
}

#[test]
fn row_26_reschedule_in_only_beyond_the_in_dampener() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let vendor = b.calendar(127);
    b.buy(&item, 8);
    let sale = b.sale(&item, 10, 3);
    let po = b.po(&item, 10, 6);
    let mut s = b.build();
    // Test the dampener outside the tolerance window.
    s.open_order_tolerance_days = 0;
    s.sources[0].vendor_calendar_id = Some(vendor);
    s.policies[0].reschedule_in_dampener_days = 2;
    let mut result = plan_in_both_orders(&s)?;
    assert!(result.planned_orders.is_empty());
    let row = assert_coverage(&result, &sale, 3, 10, [0, 10, 0], Some(6), true);
    assert_pegs(&result, row, &[(&po, 10, Late(6), None)]);
    assert_eq!(result.peggings.len(), 1);
    assert_eq!(result.peggings[0].pegged_qty, s.supplies[0].remaining_qty);
    assert_eq!(result.actions.len(), 1);
    assert_action(
        &result.actions[0],
        ActionType::RescheduleIn,
        ActionTarget::PurchaseOrderLine(external_id(&po)),
        10,
        Some(6),
        Some(3),
    );

    s.policies[0].reschedule_in_dampener_days = 3;
    result.actions.clear();
    assert_eq!(plan_in_both_orders(&s)?, result);
    Ok(())
}

#[test]
fn reschedule_out_keeps_the_receipt_that_supports_the_hard_floor() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    b.free_stock(&item, 1);
    let po = b.po(&item, 1, 0);
    b.sale(&item, 1, 1);
    let sale = b.sale(&item, 1, 2);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = Decimal::ONE;
    s.policies[0].safety_stock_policy = SafetyStockPolicy::Hard;

    // After D1 consumes opening stock, only the PO holds the floor until D2.
    let result = plan_in_both_orders(&s)?;
    let row = assert_coverage(&result, &sale, 2, 1, [1, 0, 0], Some(0), false);
    assert_pegs(&result, row, &[(&po, 1, OnTime(0), None)]);
    assert_eq!(result.actions_by_type(ActionType::Shortage).count(), 0);
    assert_eq!(result.actions_by_type(ActionType::RescheduleOut).count(), 0);

    // If both sales are due on D2, opening stock alone protects the floor.
    s.demands[0].need_date = day(2);
    let safe = plan_in_both_orders(&s)?;
    assert_eq!(safe.actions_by_type(ActionType::RescheduleOut).count(), 1);
    Ok(())
}

#[test]
fn reschedule_out_checks_the_hard_floor_until_suggested_availability() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    let po_b = b.po(&item, 1, 0);
    let po_a = b.po(&item, 2, 3);
    let friday = b.sale(&item, 1, 4);
    let saturday = b.sale(&item, 1, 5);
    let mut s = b.build();
    s.calendars[0].workday_mask = 0b001_1111;
    s.supplies[0].durable_key = "po:B".into();
    s.supplies[1].durable_key = "po:A".into();
    s.policies[0].safety_stock_qty = Decimal::ONE;
    s.policies[0].safety_stock_policy = SafetyStockPolicy::Hard;

    let result = plan_in_both_orders(&s)?;
    let row = assert_coverage(&result, &friday, 4, 1, [1, 0, 0], Some(0), false);
    assert_pegs(&result, row, &[(&po_b, 1, OnTime(0), None)]);
    let row = assert_coverage(&result, &saturday, 5, 1, [1, 0, 0], Some(3), false);
    assert_pegs(&result, row, &[(&po_a, 1, OnTime(3), None)]);

    // B holds the floor through Thursday. A is usable before Friday's sale.
    let advice: Vec<_> = result.actions_by_type(ActionType::RescheduleOut).collect();
    assert_eq!(advice.len(), 1);
    assert_action(
        advice[0],
        ActionType::RescheduleOut,
        ActionTarget::PurchaseOrderLine(external_id(&po_a)),
        2,
        Some(3),
        Some(4),
    );

    // With one processing day, a Thursday receipt cannot protect Thursday's floor.
    s.demands[0].need_date = day(3);
    s.supplies[1].fixed_receipt_date = Some(day(1));
    s.supplies[1].gr_processing_days = 1;
    s.supplies[1].available_date = Some(day(2));
    let unsafe_move = plan_in_both_orders(&s)?;
    assert_eq!(
        unsafe_move
            .actions_by_type(ActionType::RescheduleOut)
            .count(),
        0
    );
    Ok(())
}

#[test]
fn x3_reschedule_out_of_a_retained_job_preserves_excess_above_the_hard_floor()
-> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let motor = b.item("motor");
    let pump = b.item("pump");
    let gear = b.item("gear");
    b.buy(&motor, 1);
    b.buy(&pump, 1);
    b.buy(&gear, 1);
    b.free_stock(&motor, 1);
    let retained = b.work_order(&motor, 1, 2, 2, Some(0));
    let sale = b.sale(&pump, 1, 1);
    let pump_job = b.work_order(&pump, 1, 5, 6, Some(1));
    b.hard_allocation(&pump_job, &sale, 1);
    let need = b.work_order_input(&pump_job, &motor, 1, 5);
    let unused = b.work_order(&motor, 1, 1, 1, Some(0));
    let input = b.work_order_input(&unused, &gear, 1, 1);
    let purchase = b.po(&gear, 1, 3);
    let lock = b.hard_allocation(&purchase, &input, 1);
    let mut s = b.build();
    s.display_horizon_date = day(1);
    s.calc_horizon_date = day(1);
    s.retained_orders
        .insert(EnabledSupply::WorkOrder(external_id(&retained)));
    s.policies[0].safety_stock_qty = Decimal::ONE;
    s.policies[0].safety_stock_policy = SafetyStockPolicy::Hard;

    let result = plan_in_both_orders(&s)?;
    let row = assert_coverage(&result, &need, 5, 1, [1, 0, 0], Some(2), false);
    assert_pegs(&result, row, &[(&retained, 1, OnTime(2), None)]);
    let row = assert_coverage(&result, &input, 1, 1, [0, 1, 0], Some(3), true);
    assert_pegs(&result, row, &[(&purchase, 1, Late(3), Some(&lock))]);
    let unused_job = ActionTarget::WorkOrder(external_id(&unused));
    let Some(delay) = result
        .actions_by_type(ActionType::LateComponent)
        .find(|message| message.target == unused_job)
    else {
        unreachable!("the D1 motor job must report the input delay");
    };
    assert_eq!(delay.suggested_date, Some(day(3)));
    let reschedule_out_messages: Vec<_> =
        result.actions_by_type(ActionType::RescheduleOut).collect();
    assert_eq!(reschedule_out_messages.len(), 1);
    assert_action(
        reschedule_out_messages[0],
        ActionType::RescheduleOut,
        ActionTarget::WorkOrder(external_id(&retained)),
        1,
        Some(2),
        Some(5),
    );
    let cancellations: Vec<_> = result.actions_by_type(ActionType::Cancel).collect();
    assert_eq!(
        cancellations.len(),
        1,
        "the unused motor job has one excess unit on D3"
    );
    assert_action(
        cancellations[0],
        ActionType::Cancel,
        unused_job,
        1,
        Some(1),
        None,
    );
    Ok(())
}

#[test]
fn reschedule_out_messages_share_only_free_stock_above_the_floor() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    let first = b.po(&item, 2, 0);
    b.po(&item, 1, 0);
    let sale = b.sale(&item, 3, 2);
    b.hard_allocation(&first, &sale, 1);
    let mut s = b.build();
    s.supplies[0].durable_key = "po:A".into();
    s.supplies[1].durable_key = "po:B".into();
    s.policies[0].safety_stock_qty = Decimal::ONE;
    s.policies[0].safety_stock_policy = SafetyStockPolicy::Hard;

    // Each PO contributes one free unit. Only one can move to D2.
    let result = plan_in_both_orders(&s)?;
    let advice: Vec<_> = result.actions_by_type(ActionType::RescheduleOut).collect();
    assert_eq!(advice.len(), 1);
    assert_action(
        advice[0],
        ActionType::RescheduleOut,
        ActionTarget::PurchaseOrderLine(external_id(&first)),
        2,
        Some(0),
        Some(2),
    );
    Ok(())
}

#[test]
fn row_27_friday_vendor_cannot_delay_a_purchase_past_the_need() -> Result<(), PlanError> {
    for (need, processing, available) in [(1, 0, 0), (4, 1, 1)] {
        let (result, _) = friday_vendor_purchase(0, need, processing, available)?;
        assert!(result.actions.is_empty(), "{:?}", result.actions);
    }
    Ok(())
}

#[test]
fn row_27_friday_purchase_needs_no_move_for_sunday_demand() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 8);
    b.po(&item, 10, 4);
    b.sale(&item, 10, 6);
    let weekdays = b.calendar(0b001_1111);
    let mut s = b.build();
    s.sources[0].vendor_calendar_id = Some(weekdays);

    let result = plan_in_both_orders(&s)?;
    assert!(result.actions.is_empty(), "{:?}", result.actions);
    Ok(())
}

#[test]
fn row_27_purchase_release_uses_vendor_workdays_or_site_alone() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 8);
    let release = b.po_release(&item, 10, 2);
    b.sale(&item, 10, 7);
    let weekdays = b.calendar(0b001_1111);
    let mut s = b.build();
    for (vendor, need, suggested) in [
        (Some(weekdays.clone()), 7, 7),
        (None, 6, 6),
        (Some(weekdays), 6, 4),
    ] {
        s.sources[0].vendor_calendar_id = vendor;
        s.demands[0].need_date = day(need);
        let result = plan_in_both_orders(&s)?;
        assert_eq!(result.actions.len(), 1);
        assert_action(
            &result.actions[0],
            ActionType::RescheduleOut,
            ActionTarget::PurchaseOrderLineRelease(external_id(&release)),
            10,
            Some(2),
            Some(suggested),
        );
    }
    Ok(())
}

#[test]
fn row_27_reschedule_out_to_the_first_need_less_receiving_time() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 8);
    let first = b.sale(&item, 4, 6);
    let second = b.sale(&item, 6, 9);
    let po = b.po(&item, 10, 2);
    let mut s = b.build();
    for (processing, available, suggested, threshold) in [(0, 2, 6, 4), (1, 3, 5, 3)] {
        s.supplies[0].gr_processing_days = processing;
        s.supplies[0].available_date = Some(day(available));
        s.policies[0].gr_processing_days = processing;
        s.policies[0].reschedule_out_dampener_days = threshold - 1;
        let mut result = plan_in_both_orders(&s)?;
        assert!(result.planned_orders.is_empty());
        for (sale, qty, need) in [(&first, 4, 6), (&second, 6, 9)] {
            let row = assert_coverage(
                &result,
                sale,
                need,
                qty,
                [qty, 0, 0],
                Some(available),
                false,
            );
            assert_pegs(&result, row, &[(&po, qty, OnTime(available), None)]);
        }
        let assigned: Decimal = result.peggings.iter().map(|p| p.pegged_qty).sum();
        assert_eq!(assigned, s.supplies[0].remaining_qty);
        assert_eq!(result.actions.len(), 1);
        assert_action(
            &result.actions[0],
            ActionType::RescheduleOut,
            ActionTarget::PurchaseOrderLine(external_id(&po)),
            10,
            Some(2),
            Some(suggested),
        );
        s.policies[0].reschedule_out_dampener_days = threshold;
        result.actions.clear();
        assert_eq!(plan_in_both_orders(&s)?, result);
    }
    Ok(())
}

fn fenced_assembly() -> (SnapshotBuilder, PoolNodeKey, DemandRef, SupplyRef) {
    let mut b = SnapshotBuilder::default();
    let item = b.item("pump");
    let part = b.item("gear");
    let bom = b.bom(&item);
    b.component(&bom, &part, 1);
    b.make(&item, &bom, 2);
    b.buy(&part, 1);
    let stock = b.free_stock(&part, 1);
    let sale = b.sale(&item, 1, 3);
    (b, item, sale, stock)
}

#[test]
fn row_28_time_fence_delays_release_and_component_need() -> Result<(), PlanError> {
    let (b, item, sale, stock) = fenced_assembly();
    let mut s = b.build();
    // When D3 is closed, work back from D2 for the ideal start. The first
    // open day outside the fence is D4.
    for (fence, closed, required, release, available) in [
        (3, false, 1, 3, 5),
        (0, false, 1, 1, 3),
        (1, false, 1, 1, 3),
        (3, true, 0, 4, 6),
    ] {
        s.policies[0].planning_time_fence_days = fence;
        s.calendars[0].exceptions.insert(day(3), !closed);
        let result = plan_in_both_orders(&s)?;
        assert!(result.actions.is_empty());
        assert_eq!(result.planned_orders.len(), 1);
        let order = &result.planned_orders[0];
        let work = assert_order(
            order,
            &item,
            OrderType::Work,
            1,
            [required, release, available, available],
        );
        let late = available > 3;
        let (coverage, timing) = if late {
            ([0, 1, 0], Late(available))
        } else {
            ([1, 0, 0], OnTime(available))
        };
        let row = assert_coverage(&result, &sale, 3, 1, coverage, Some(available), late);
        assert_pegs(&result, row, &[(&work, 1, timing, None)]);
        let input = assert_coverage(
            &result,
            &DemandRef::PlannedWorkOrder(order.id),
            release,
            1,
            [1, 0, 0],
            Some(0),
            false,
        );
        assert_pegs(&result, input, &[(&stock, 1, OnHand, None)]);
        assert_lots_fully_used(&result);
    }
    Ok(())
}

#[test]
fn row_29_existing_supply_through_fenced_availability_prevents_explosion() -> Result<(), PlanError>
{
    for arrival in [4, 5, 2] {
        let (mut b, item, sale, _) = fenced_assembly();
        let supply = if arrival == 2 {
            b.firm_planned_order(&item, 1, arrival, OrderType::Purchase)
        } else {
            b.po(&item, 1, arrival)
        };
        let mut s = b.build();
        if arrival == 2 {
            s.supplies[0].start_date = Some(day(1));
            s.supplies[0].remaining_run_days = Some(1);
        }
        s.policies[0].planning_time_fence_days = 3;
        let result = plan_in_both_orders(&s)?;
        assert!(result.planned_orders.is_empty());
        assert_eq!(result.requirements.len(), 1);
        let late = arrival > 3;
        let (coverage, timing) = if late {
            ([0, 1, 0], Late(arrival))
        } else {
            ([1, 0, 0], OnTime(arrival))
        };
        let row = assert_coverage(&result, &sale, 3, 1, coverage, Some(arrival), late);
        assert_pegs(&result, row, &[(&supply, 1, timing, None)]);
        assert_eq!(result.peggings.len(), 1);
        assert_eq!(result.peggings[0].pegged_qty, s.supplies[0].remaining_qty);
        if arrival == 2 {
            assert_eq!(result.actions.len(), 1);
            assert_action(
                &result.actions[0],
                ActionType::RescheduleOut,
                ActionTarget::FirmPlannedOrder(external_id(&supply)),
                1,
                Some(2),
                Some(3),
            );
            s.policies[0].planning_time_fence_days = 0;
            assert_eq!(plan_in_both_orders(&s)?, result);
        }
    }
    Ok(())
}

#[track_caller]
fn assert_purchase_advice(
    result: &PlanningResult,
    receipt: &SupplyRef,
    action_type: ActionType,
    qty: i32,
    date: i32,
) {
    let target = ActionTarget::PurchaseOrderLine(external_id(receipt));
    let mut messages = result.actions.iter().filter(|a| a.target == target);
    let Some(message) = messages.next() else {
        unreachable!("missing recommendation for {target:?}");
    };
    assert!(messages.next().is_none(), "duplicate advice for {target:?}");
    assert_action(message, action_type, target, qty, Some(date), None);
}

#[test]
fn review_receipt_only_when_delayed_make_arrives_later() -> Result<(), PlanError> {
    for (lead, projected, action_type, quantity) in [
        (8, 10, ActionType::ReviewDisplacedReceipt, 6),
        (0, 2, ActionType::Cancel, 10),
        (1, 3, ActionType::Cancel, 10),
        (2, 4, ActionType::Cancel, 10),
    ] {
        let mut b = SnapshotBuilder::default();
        let pump = b.item("pump");
        let part = b.item("gear");
        let bom = b.bom(&pump);
        b.component(&bom, &part, 1);
        b.make(&pump, &bom, 2);
        b.buy(&part, lead);
        let sale = b.sale(&pump, 6, 2);
        let po = b.po(&pump, 10, 4);
        let later = b.po(&pump, 3, 11);
        let make = b.work_order(&pump, 6, 0, 2, Some(2));
        b.work_order_input(&make, &part, 6, 0);
        let result = plan_in_both_orders(&b.build())?;
        assert!(result.planned_orders_for_node(&pump).next().is_none());
        let (coverage, timing) = if projected > 2 {
            ([0, 6, 0], Late(projected))
        } else {
            ([6, 0, 0], OnTime(2))
        };
        let row = assert_coverage(
            &result,
            &sale,
            2,
            6,
            coverage,
            Some(projected),
            projected > 2,
        );
        assert_pegs(&result, row, &[(&make, 6, timing, None)]);
        assert_purchase_advice(&result, &po, action_type, quantity, 4);
        assert_purchase_advice(&result, &later, ActionType::Cancel, 3, 11);
    }
    Ok(())
}

#[test]
fn purchase_under_review_for_a_delayed_make_is_not_rescheduled_out() -> Result<(), PlanError> {
    for gear_day in [0, 2] {
        let mut b = SnapshotBuilder::default();
        let pump = b.item("pump");
        let gear = b.item("gear");
        let bom = b.bom(&pump);
        b.component(&bom, &gear, 1);
        b.make(&pump, &bom, 1);
        b.buy(&gear, 2);
        let early = b.sale(&pump, 1, 1);
        let later = b.sale(&pump, 1, 5);
        let purchase = b.po(&pump, 2, 2);
        let component = b.po(&gear, 1, gear_day);
        let make = b.work_order(&pump, 1, 0, 1, Some(1));
        let line = b.work_order_input(&make, &gear, 1, 0);
        let result = plan_in_both_orders(&b.build())?;

        // Only the component arrival changes. The make nets on D1 in both runs.
        assert!(result.planned_orders.is_empty());
        let projected = gear_day + 1;
        let delayed = gear_day == 2;
        let coverage = if delayed { [0, 1, 0] } else { [1, 0, 0] };
        let input = assert_coverage(&result, &line, 0, 1, coverage, Some(gear_day), delayed);
        let timing = if delayed { Late(2) } else { OnTime(0) };
        assert_pegs(&result, input, &[(&component, 1, timing, None)]);
        let first = assert_coverage(&result, &early, 1, 1, coverage, Some(projected), delayed);
        let timing = if delayed { Late(3) } else { OnTime(1) };
        assert_pegs(&result, first, &[(&make, 1, timing, None)]);
        let second = assert_coverage(&result, &later, 5, 1, [1, 0, 0], Some(2), false);
        assert_pegs(&result, second, &[(&purchase, 1, OnTime(2), None)]);

        let target = ActionTarget::PurchaseOrderLine(external_id(&purchase));
        let messages: Vec<_> = result
            .actions
            .iter()
            .filter(|a| a.target == target)
            .map(|a| {
                (
                    a.action_type,
                    a.scheduled_qty,
                    a.scheduled_date,
                    a.suggested_date,
                    a.suggested_qty,
                )
            })
            .collect();
        let unassigned = |action_type| (action_type, Some(Decimal::ONE), Some(day(2)), None, None);
        if delayed {
            assert_eq!(messages, [unassigned(ActionType::ReviewDisplacedReceipt)]);
        } else {
            let reschedule_out = (
                ActionType::RescheduleOut,
                Some(Decimal::TWO),
                Some(day(2)),
                Some(day(5)),
                None,
            );
            let decrease = (
                ActionType::DecreaseQty,
                Some(Decimal::TWO),
                Some(day(2)),
                None,
                Some(Decimal::ONE),
            );
            assert_eq!(messages, [decrease, reschedule_out]);
        }
    }
    Ok(())
}

#[test]
fn displaced_receipt_stays_under_review_after_firming_the_delayed_make() -> Result<(), PlanError> {
    for supply_type in [
        SupplyType::PlannedOrder,
        SupplyType::FirmPlannedOrder,
        SupplyType::WorkOrder,
    ] {
        let mut b = SnapshotBuilder::default();
        let pump = b.item("pump");
        let part = b.item("gear");
        let bom = b.bom(&pump);
        b.component(&bom, &part, 1);
        b.make(&pump, &bom, 1);
        b.buy(&part, 2);
        let sale = b.sale(&pump, 1, 1);
        let po = b.po(&pump, 1, 2);
        let existing = match supply_type {
            SupplyType::PlannedOrder => None,
            SupplyType::FirmPlannedOrder => {
                let job = b.firm_planned_order(&pump, 1, 1, OrderType::Work);
                b.firm_planned_order_line(&job, &part, 1, 0);
                Some(job)
            }
            SupplyType::WorkOrder => {
                let job = b.work_order(&pump, 1, 0, 1, Some(1));
                b.work_order_input(&job, &part, 1, 0);
                Some(job)
            }
            _ => unreachable!("unexpected make state"),
        };
        let mut s = b.build();
        if supply_type == SupplyType::FirmPlannedOrder {
            s.supplies[1].start_date = Some(day(0));
            s.supplies[1].remaining_run_days = Some(1);
        }
        let result = plan_in_both_orders(&s)?;
        let Some(supply) = existing else {
            assert!(result.planned_orders.is_empty());
            let row = assert_coverage(&result, &sale, 1, 1, [0, 1, 0], Some(2), true);
            assert_pegs(&result, row, &[(&po, 1, Late(2), None)]);
            assert_eq!(result.actions_by_type(ActionType::RescheduleIn).count(), 1);
            continue;
        };
        let row = assert_coverage(&result, &sale, 1, 1, [0, 1, 0], Some(3), true);
        assert_pegs(&result, row, &[(&supply, 1, Late(3), None)]);
        assert_purchase_advice(&result, &po, ActionType::ReviewDisplacedReceipt, 1, 2);
        if supply_type == SupplyType::WorkOrder {
            let reschedule_in: Vec<_> = result.actions_by_type(ActionType::RescheduleIn).collect();
            assert_eq!(reschedule_in.len(), 1);
            assert_action(
                reschedule_in[0],
                ActionType::RescheduleIn,
                ActionTarget::WorkOrder(external_id(&supply)),
                1,
                Some(3),
                Some(1),
            );
        }
    }
    Ok(())
}

#[test]
fn displaced_receipt_for_undispatched_transfer_preserves_both_reschedule_in_messages()
-> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let site = b.site(&ExtKey("daily".into()));
    let origin = b.item_at("pump", &site);
    let dest = b.item("pump");
    b.buy(&origin, 2);
    b.transfer(&dest, &site, 1);
    let (leg, dispatch) = b.transfer_awaiting_dispatch("line", &dest, &site, 1, 0, 1);
    let input = b.po(&origin, 1, 2);
    let alternative = b.po(&dest, 1, 2);
    let sale = b.sale(&dest, 1, 1);
    let result = plan_in_both_orders(&b.build())?;
    let row = assert_coverage(&result, &dispatch, 0, 1, [0, 1, 0], Some(2), true);
    assert_pegs(&result, row, &[(&input, 1, Late(2), None)]);
    let row = assert_coverage(&result, &sale, 1, 1, [0, 1, 0], Some(3), true);
    assert_pegs(&result, row, &[(&leg, 1, Late(3), None)]);
    assert_purchase_advice(
        &result,
        &alternative,
        ActionType::ReviewDisplacedReceipt,
        1,
        2,
    );
    assert_eq!(result.actions_by_type(ActionType::RescheduleIn).count(), 2);
    for (target, from, to) in [
        (
            ActionTarget::TransferAwaitingDispatch(external_id(&leg)),
            3,
            1,
        ),
        (ActionTarget::PurchaseOrderLine(external_id(&input)), 2, 0),
    ] {
        let advice = result
            .actions_by_type(ActionType::RescheduleIn)
            .find(|a| a.target == target)
            .expect("missing reschedule_in");
        assert_action(
            advice,
            ActionType::RescheduleIn,
            target,
            1,
            Some(from),
            Some(to),
        );
    }
    Ok(())
}

#[test]
fn displaced_receipt_requires_a_soft_peg_and_a_strictly_earlier_date() -> Result<(), PlanError> {
    for (reserved, arrival) in [(true, 2), (false, 3)] {
        let mut b = SnapshotBuilder::default();
        let pump = b.item("pump");
        let part = b.item("gear");
        b.buy(&pump, 4);
        b.buy(&part, 2);
        let job = b.work_order(&pump, 1, 0, 1, Some(1));
        b.work_order_input(&job, &part, 1, 0);
        let sale = b.sale(&pump, 1, 1);
        let lock = reserved.then(|| b.hard_allocation(&job, &sale, 1));
        let alternative = b.po(&pump, 1, arrival);
        let result = plan_in_both_orders(&b.build())?;
        let row = assert_coverage(&result, &sale, 1, 1, [0, 1, 0], Some(3), true);
        assert_pegs(&result, row, &[(&job, 1, Late(3), lock.as_ref())]);
        assert_purchase_advice(&result, &alternative, ActionType::Cancel, 1, arrival);
    }
    Ok(())
}

#[test]
fn t5_rescheduled_out_receipt_keeps_excess_advice_for_its_unassigned_unit() -> Result<(), PlanError>
{
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    b.free_stock(&item, 1);
    let po = b.po(&item, 2, 1);
    let sale = b.sale(&item, 1, 3);
    let lock = b.hard_allocation(&po, &sale, 1);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = Decimal::ONE;
    s.policies[0].safety_stock_policy = SafetyStockPolicy::Hard;

    let result = plan(&s)?;
    let row = assert_coverage(&result, &sale, 3, 1, [1, 0, 0], Some(1), false);
    assert_pegs(&result, row, &[(&po, 1, OnTime(1), Some(&lock))]);
    let target = ActionTarget::PurchaseOrderLine(external_id(&po));
    let reschedule_out_messages: Vec<_> =
        result.actions_by_type(ActionType::RescheduleOut).collect();
    assert_eq!(reschedule_out_messages.len(), 1);
    assert_action(
        reschedule_out_messages[0],
        ActionType::RescheduleOut,
        target.clone(),
        2,
        Some(1),
        Some(3),
    );
    let decreases: Vec<_> = result.actions_by_type(ActionType::DecreaseQty).collect();
    assert_eq!(decreases.len(), 1);
    assert_action(
        decreases[0],
        ActionType::DecreaseQty,
        target,
        2,
        Some(1),
        None,
    );
    assert_eq!(decreases[0].suggested_qty, Some(Decimal::ONE));
    Ok(())
}

#[test]
fn purchase_restoring_the_soft_floor_is_not_excess() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 2);
    b.po(&item, 5, 2);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = 5.into();
    s.policies[0].safety_stock_policy = SafetyStockPolicy::Soft;

    let result = plan(&s)?;
    assert!(result.planned_orders.is_empty());
    assert!(result.actions.is_empty(), "{:?}", result.actions);
    Ok(())
}

#[test]
fn soft_floor_recovery_gives_no_suggested_date_for_another_item() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 2);
    b.po(&item, 5, 2);
    let other = b.item("motor");
    let sale = b.sale(&other, 1, 1);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = 5.into();
    s.policies[0].safety_stock_policy = SafetyStockPolicy::Soft;
    s.policies[1].planning_method = PlanningMethod::None;

    let result = plan(&s)?;
    let missing = assert_coverage(&result, &sale, 1, 1, [0, 0, 1], None, true);
    assert_eq!(result.actions.len(), 1);
    assert_action(
        &result.actions[0],
        ActionType::Shortage,
        ActionTarget::Requirement(missing.id),
        1,
        Some(1),
        None,
    );
    Ok(())
}

#[test]
fn purchase_holding_the_soft_floor_until_a_sale_stays_on_time() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 2);
    let po = b.po(&item, 5, 2);
    let sale = b.sale(&item, 5, 4);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = 5.into();
    s.policies[0].safety_stock_policy = SafetyStockPolicy::Soft;

    let result = plan(&s)?;
    let row = assert_coverage(&result, &sale, 4, 5, [5, 0, 0], Some(2), false);
    assert_pegs(&result, row, &[(&po, 5, OnTime(2), None)]);
    assert!(result.actions.is_empty(), "{:?}", result.actions);
    Ok(())
}

#[test]
fn purchase_above_the_soft_floor_can_move_to_the_sale_date() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 2);
    b.free_stock(&item, 5);
    let po = b.po(&item, 3, 2);
    b.sale(&item, 7, 4);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = 5.into();
    s.policies[0].safety_stock_policy = SafetyStockPolicy::Soft;

    let result = plan(&s)?;
    let advice: Vec<_> = result.actions_by_type(ActionType::RescheduleOut).collect();
    assert_eq!(advice.len(), 1);
    assert_action(
        advice[0],
        ActionType::RescheduleOut,
        ActionTarget::PurchaseOrderLine(external_id(&po)),
        3,
        Some(2),
        Some(4),
    );
    Ok(())
}

#[test]
fn only_purchase_units_above_the_soft_floor_are_excess() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 2);
    let po = b.po(&item, 7, 2);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = 5.into();
    s.policies[0].safety_stock_policy = SafetyStockPolicy::Soft;

    let result = plan(&s)?;
    assert_eq!(result.actions.len(), 1);
    assert_purchase_advice(&result, &po, ActionType::DecreaseQty, 7, 2);
    assert_eq!(result.actions[0].suggested_qty, Some(5.into()));
    assert!(result.actions[0].reason.contains("soft safety stock"));
    Ok(())
}

#[test]
fn purchase_restoring_the_hard_floor_is_not_excess() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 2);
    let po = b.po(&item, 5, 2);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = 5.into();
    s.policies[0].safety_stock_policy = SafetyStockPolicy::Hard;

    let result = plan(&s)?;
    assert!(result.planned_orders.is_empty());
    assert!(result.peggings.is_empty());
    let breaches: Vec<_> = result.actions_by_type(ActionType::Shortage).collect();
    assert_eq!(breaches.len(), 1);
    assert_action(
        breaches[0],
        ActionType::Shortage,
        ActionTarget::ItemSitePool,
        5,
        Some(0),
        Some(2),
    );
    assert_eq!(
        result
            .actions_by_type(ActionType::ExcessWithinHorizon)
            .count(),
        0
    );

    s.supplies[0].remaining_qty = 7.into();
    let result = plan(&s)?;
    assert_purchase_advice(&result, &po, ActionType::DecreaseQty, 7, 2);
    assert_eq!(result.actions[0].suggested_qty, Some(5.into()));
    Ok(())
}

#[test]
fn excess_receipts_share_only_the_margin_that_survives_later_needs() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 2);
    b.free_stock(&item, 5);
    b.sale(&item, 5, 3);
    let first = b.po(&item, 4, 1);
    let last = b.po(&item, 3, 2);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = 5.into();
    s.policies[0].safety_stock_policy = SafetyStockPolicy::Hard;
    let result = plan_in_both_orders(&s)?;
    assert!(result.planned_orders.is_empty());
    // D3 consumes opening stock. Keep all four on D1 and one of the three on D2.
    assert!(
        !result
            .actions
            .iter()
            .any(|a| a.target == ActionTarget::PurchaseOrderLine(external_id(&first)))
    );
    assert_purchase_advice(&result, &last, ActionType::DecreaseQty, 3, 2);
    assert_eq!(result.actions[0].suggested_qty, Some(Decimal::ONE));
    Ok(())
}

#[test]
fn review_dated_receipt_when_the_pegged_make_becomes_uncertain() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let gear = b.item("gear");
    let bom = b.bom(&pump);
    b.component(&bom, &gear, 1);
    b.make(&pump, &bom, 2);
    let sale = b.sale(&pump, 6, 2);
    let alternative = b.po(&pump, 6, 4);
    let components = b.po(&gear, 5, 8);
    let job = b.work_order(&pump, 6, 0, 2, Some(2));
    let line = b.work_order_input(&job, &gear, 6, 0);
    let mut snapshot = b.build();
    snapshot.policies[1].planning_method = PlanningMethod::None;

    let result = plan(&snapshot)?;
    snapshot.supplies.reverse();
    snapshot.policies.reverse();
    assert_eq!(plan(&snapshot)?, result);
    assert!(result.planned_orders.is_empty());
    let input = assert_coverage(&result, &line, 0, 6, [0, 5, 1], None, true);
    assert_pegs(&result, input, &[(&components, 5, Late(8), None)]);
    let customer = assert_coverage(&result, &sale, 2, 6, [0, 0, 6], None, true);
    assert_pegs(&result, customer, &[(&job, 6, Unknown, None)]);
    assert_purchase_advice(
        &result,
        &alternative,
        ActionType::ReviewDisplacedReceipt,
        6,
        4,
    );
    Ok(())
}

#[test]
fn displaced_quantity_counts_only_free_units_and_each_late_peg_once() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let gear = b.item("gear");
    let bom = b.bom(&pump);
    b.component(&bom, &gear, 1);
    b.make(&pump, &bom, 2);
    b.buy(&gear, 8);
    b.sale(&pump, 6, 2);
    let reserved = b.sale(&pump, 2, 4);
    let second = b.po(&pump, 8, 4);
    let first = b.po(&pump, 4, 4);
    b.hard_allocation(&first, &reserved, 2);
    let spare = b.po(&pump, 3, 5);
    let project = PoolNodeKey {
        demand_pool_id: ExtKey("project".into()),
        ..pump.clone()
    };
    let isolated = b.po(&project, 6, 3);
    // The job looks earlier than both POs, but its own input pushes it to D11.
    let job = b.work_order(&pump, 6, 0, 3, Some(3));
    b.work_order_input(&job, &gear, 6, 0);
    let mut snapshot = b.build();
    snapshot.supplies[0].durable_key = "purchase:B".into();
    snapshot.supplies[1].durable_key = "purchase:A".into();
    let result = plan_in_both_orders(&snapshot)?;

    // Two free units on A and four on B account for the entire delayed six.
    assert_eq!(
        result
            .actions_by_type(ActionType::ReviewDisplacedReceipt)
            .count(),
        2
    );
    for (receipt, action_type, qty, date) in [
        (first, ActionType::ReviewDisplacedReceipt, 2, 4),
        (second, ActionType::ReviewDisplacedReceipt, 4, 4),
        (spare, ActionType::Cancel, 3, 5),
        (isolated, ActionType::Cancel, 6, 3),
    ] {
        assert_purchase_advice(&result, &receipt, action_type, qty, date);
    }
    Ok(())
}

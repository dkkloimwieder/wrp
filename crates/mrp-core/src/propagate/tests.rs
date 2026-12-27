use crate::{
    ActionMessage, ActionTarget, ActionType, DemandRef, OrderType, Pegging, PlanError,
    PlanningMethod, PlanningResult, PlanningSnapshot, PoolNodeKey, Requirement, SupplyRef,
    SupplyType,
    fixture::{SnapshotBuilder, day},
    graph, net,
    schedule::CalendarIndex,
    validate,
};

mod reconcile;

fn project(snapshot: &PlanningSnapshot) -> Result<PlanningResult, PlanError> {
    validate(snapshot)?;
    let calendars = CalendarIndex::new(snapshot)?;
    let (mut result, inputs) = net::run::<false>(
        snapshot,
        &graph::build(snapshot)?,
        &calendars,
        &Default::default(),
    )?;
    super::run(snapshot, &calendars, inputs, &mut result)?;
    Ok(result.into_owned())
}

fn requirement<'a>(result: &'a PlanningResult, demand: &DemandRef) -> &'a Requirement {
    let Some(row) = result.requirement(demand) else {
        unreachable!("expected exactly one requirement for {demand:?}");
    };
    row
}

fn only_peg<'a>(result: &'a PlanningResult, demand: &DemandRef) -> &'a Pegging {
    let row = requirement(result, demand);
    let mut pegs = result.pegs(row.id);
    let Some(peg) = pegs.next() else {
        unreachable!("expected a peg for {demand:?}");
    };
    assert!(pegs.next().is_none(), "expected one peg for {demand:?}");
    peg
}

fn assert_dated(result: &PlanningResult, demand: &DemandRef, date: i32, late: bool) {
    let peg = only_peg(result, demand);
    assert_eq!(peg.effective_avail_date, Some(day(date)));
    assert!(!peg.supply_uncertain);
    assert_eq!(peg.late, late);
    assert_eq!(
        requirement(result, demand).projected_coverage_date,
        Some(day(date))
    );
}

fn assert_unknown(result: &PlanningResult, demand: &DemandRef) {
    let peg = only_peg(result, demand);
    assert!(peg.supply_uncertain);
    assert_eq!(peg.effective_avail_date, None);
    assert!(!peg.late);
    assert_eq!(requirement(result, demand).projected_coverage_date, None);
}

fn assert_coverage(
    row: &Requirement,
    [on_time, late, uncovered]: [i32; 3],
    date: Option<i32>,
    at_risk: bool,
) {
    assert_eq!(row.covered_on_time_qty, on_time.into());
    assert_eq!(row.covered_late_qty, late.into());
    assert_eq!(row.uncovered_qty, uncovered.into());
    assert_eq!(row.projected_coverage_date, date.map(day));
    assert_eq!(row.at_risk, at_risk);
}

fn work_target(job: &SupplyRef) -> ActionTarget {
    let SupplyRef::External {
        supply_type: SupplyType::WorkOrder,
        id,
    } = job
    else {
        unreachable!("expected a work order, got {job:?}");
    };
    ActionTarget::WorkOrder(id.clone())
}

fn assert_late_component(
    message: &ActionMessage,
    target: ActionTarget,
    node: &PoolNodeKey,
    scheduled: i32,
    suggested: Option<i32>,
    quantity: i32,
) {
    assert_eq!(message.action_type, ActionType::LateComponent);
    assert_eq!(message.target, target);
    assert_eq!(&message.node, node);
    assert_eq!(message.scheduled_date, Some(day(scheduled)));
    assert_eq!(message.suggested_date, suggested.map(day));
    assert_eq!(message.scheduled_qty, Some(quantity.into()));
    assert_eq!(message.suggested_qty, None);
}

fn assert_cycle(message: &ActionMessage, target: ActionTarget, node: &PoolNodeKey) {
    assert_eq!(message.action_type, ActionType::DependencyCycle);
    assert_eq!(message.target, target);
    assert_eq!(&message.node, node);
    assert!(message.reason.contains(&node.item_id.0));
}

#[test]
fn row_06_delayed_component_moves_completion_but_not_release() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let parent = b.item("assembly");
    let part = b.item("motor");
    let bom = b.bom(&parent);
    b.component(&bom, &part, 1);
    b.make(&parent, &bom, 5);
    b.buy(&part, 10);
    let sale = b.sale(&parent, 1, 2);
    b.po(&part, 1, 3);
    let mut snapshot = b.build();

    for (arrival, completion) in [(3, 8), (0, 5)] {
        snapshot.supplies[0].fixed_receipt_date = Some(day(arrival));
        snapshot.supplies[0].available_date = Some(day(arrival));
        let result = project(&snapshot)?;
        let [job] = result.planned_orders.as_slice() else {
            unreachable!("expected only the planned assembly order");
        };
        assert_eq!(job.required_release_date, day(-3));
        assert_eq!(job.release_date, day(0));
        let input = DemandRef::PlannedWorkOrder(job.id);
        assert_eq!(requirement(&result, &input).need_date, day(0));
        assert_eq!(job.available_date, day(5));
        assert_eq!(job.projected_available_date, Some(day(completion)));
        assert_dated(&result, &sale, completion, true);
        assert_eq!(result.actions[0].action_type, ActionType::PastDueRelease);
        if arrival == 3 {
            assert_eq!(result.actions.len(), 3);
            assert_eq!(result.actions_by_type(ActionType::RescheduleIn).count(), 1);
            assert_late_component(
                &result.actions[1],
                ActionTarget::PlannedOrder(job.id),
                &parent,
                5,
                Some(8),
                1,
            );
        } else {
            assert_eq!(result.actions.len(), 1);
        }
    }
    Ok(())
}

#[test]
fn row_11_shared_batch_delays_only_its_two_customers() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let parent = b.item("assembly");
    let part = b.item("motor");
    let other = b.item("unrelated");
    for node in [&parent, &part, &other] {
        b.buy(node, 20);
    }
    let job = b.work_order(&parent, 10, 1, 4, Some(3));
    let input = b.work_order_input(&job, &part, 10, 1);
    b.po(&part, 10, 6);
    let first = b.sale(&parent, 4, 4);
    let second = b.sale(&parent, 6, 5);
    let third = b.sale(&other, 1, 4);
    b.free_stock(&other, 1);

    let result = project(&b.build())?;
    assert_eq!(result.requirements.len(), 4);
    assert_eq!(requirement(&result, &input).required_qty, 10.into());
    for (sale, qty) in [(first, 4), (second, 6)] {
        let peg = only_peg(&result, &sale);
        assert_eq!(peg.supply, job);
        assert_eq!(peg.pegged_qty, qty.into());
        assert_dated(&result, &sale, 9, true);
        assert_coverage(requirement(&result, &sale), [0, qty, 0], Some(9), true);
    }
    let stock = only_peg(&result, &third);
    assert_eq!(stock.effective_avail_date, None);
    assert!(!stock.supply_uncertain && !stock.late);
    assert_coverage(requirement(&result, &third), [1, 0, 0], Some(0), false);
    Ok(())
}

#[test]
fn row_12_only_undispatched_units_wait_for_origin_stock() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let daily = b.calendar(127);
    let site = b.site(&daily);
    let origin = b.item_at("part", &site);
    let dest = b.item("part");
    b.buy(&origin, 20);
    b.buy(&dest, 20);
    let transit = b.transfer_in_transit("line", &dest, &site, 35, 3);
    let (waiting, dispatch) = b.transfer_awaiting_dispatch("line", &dest, &site, 40, 1, 4);
    b.po(&origin, 40, 6);
    let first = b.sale(&dest, 35, 3);
    let second = b.sale(&dest, 40, 4);

    let result = project(&b.build())?;
    assert_eq!(only_peg(&result, &first).supply, transit);
    assert_eq!(only_peg(&result, &second).supply, waiting);
    assert_dated(&result, &dispatch, 6, true);
    assert_dated(&result, &first, 3, false);
    assert_dated(&result, &second, 9, true);
    assert_coverage(requirement(&result, &first), [35, 0, 0], Some(3), false);
    assert_coverage(requirement(&result, &second), [0, 40, 0], Some(9), true);
    Ok(())
}

#[test]
fn row_12_one_hard_reservation_spans_both_transfer_legs() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let daily = b.calendar(127);
    let site = b.site(&daily);
    let origin = b.item_at("part", &site);
    let dest = b.item("part");
    b.buy(&origin, 20);
    b.buy(&dest, 20);
    let transit = b.transfer_in_transit("line", &dest, &site, 35, 3);
    let (waiting, _) = b.transfer_awaiting_dispatch("line", &dest, &site, 40, 1, 4);
    b.po(&origin, 40, 6);
    let sale = b.sale(&dest, 50, 4);
    let allocation = b.hard_allocation(&transit, &sale, 35);
    b.hard_allocation_portion(&allocation, &waiting, &sale, 15);

    let result = project(&b.build())?;
    let row = requirement(&result, &sale);
    assert_eq!(result.pegs(row.id).count(), 2);
    for (leg, qty, date, late) in [(transit, 35, 3, false), (waiting, 15, 9, true)] {
        let Some(peg) = result.pegs(row.id).find(|peg| peg.supply == leg) else {
            unreachable!("expected a reservation on transfer leg {leg:?}");
        };
        assert_eq!(peg.pegging_type, crate::PeggingType::Hard);
        assert_eq!(peg.allocation_line_id.as_ref(), Some(&allocation));
        assert_eq!(peg.pegged_qty, qty.into());
        assert_eq!(peg.effective_avail_date, Some(day(date)));
        assert_eq!(peg.late, late);
    }
    assert_coverage(row, [35, 15, 0], Some(9), true);
    Ok(())
}

#[test]
fn planned_purchase_keeps_vendor_date_and_work_waits_across_weekend() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let parent = b.item("assembly");
    let part = b.item("part");
    let bom = b.bom(&parent);
    b.make(&parent, &bom, 2);
    b.component(&bom, &part, 1);
    let vendor = b.calendar(0b001_0001); // Monday and Friday
    b.buy(&part, 1);
    let sale = b.sale(&parent, 1, 2);
    let mut snapshot = b.build();
    snapshot.sources[1].vendor_calendar_id = Some(vendor);
    snapshot.calendars[0].workday_mask = 0b001_1111;
    snapshot.policies[0].gr_processing_days = 1;
    let result = project(&snapshot)?;
    let [job, purchase] = result.planned_orders.as_slice() else {
        unreachable!("expected a job and its purchase");
    };
    assert_eq!(purchase.available_date, day(4));
    assert_eq!(purchase.projected_available_date, Some(day(4)));
    // Friday start, Monday and Tuesday production, Wednesday GR.
    assert_eq!(job.projected_available_date, Some(day(9)));
    assert_dated(&result, &sale, 9, true);
    Ok(())
}

#[test]
fn planned_transfer_uses_elapsed_transit_and_destination_processing() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let weekdays = b.calendar(0b001_1111);
    let site = b.site(&weekdays);
    let origin = b.item_at("part", &site);
    let dest = b.item("part");
    b.buy(&origin, 20);
    b.transfer(&dest, &site, 2);
    b.po(&origin, 1, 4);
    let sale = b.sale(&dest, 1, 1);
    let mut snapshot = b.build();
    snapshot.policies[1].gr_processing_days = 1;
    snapshot.calendars[0].exceptions.insert(day(7), false);
    let result = project(&snapshot)?;
    // Friday dispatch, Sunday arrival, closed Monday, Tuesday GR.
    let order = &result.planned_orders[0];
    assert_eq!(order.available_date, day(3));
    assert_eq!(order.projected_available_date, Some(day(8)));
    assert_dated(&result, &sale, 8, true);
    assert_eq!(result.actions.len(), 3);
    assert_eq!(result.actions_by_type(ActionType::RescheduleIn).count(), 1);
    assert_eq!(result.actions[0].action_type, ActionType::PastDueRelease);
    assert_late_component(
        &result.actions[1],
        ActionTarget::PlannedOrder(order.id),
        &dest,
        3,
        Some(8),
        1,
    );
    Ok(())
}

#[test]
fn work_starts_no_earlier_than_day_zero_and_waits_for_every_input() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let product = b.item("product");
    let motor = b.item("motor");
    let case = b.item("case");
    for item in [&product, &motor, &case] {
        b.buy(item, 20);
    }
    let job = b.work_order(&product, 1, -3, 1, Some(4));
    let motor_input = b.work_order_input(&job, &motor, 1, -3);
    b.work_order_input(&job, &case, 1, -3);
    let reserved = b.hard_inventory(&motor, 1);
    b.hard_allocation(&reserved, &motor_input, 1);
    b.free_stock(&case, 1);
    b.po(&case, 1, 5);
    let sale = b.sale(&product, 1, 1);
    let mut snapshot = b.build();
    let result = project(&snapshot)?;
    assert_eq!(
        requirement(&result, &motor_input).projected_coverage_date,
        Some(day(0))
    );
    assert_dated(&result, &sale, 4, true);
    let messages: Vec<_> = result.actions_by_type(ActionType::LateComponent).collect();
    assert_eq!(messages.len(), 1);
    assert_late_component(messages[0], work_target(&job), &product, 1, Some(4), 1);

    snapshot.opening_stock.retain(|stock| stock.node != case);
    assert_dated(&project(&snapshot)?, &sale, 9, true);
    snapshot.supplies[0].revised_eta_date = Some(day(12));
    let revised = project(&snapshot)?;
    assert_dated(&revised, &sale, 12, true);
    let messages: Vec<_> = revised.actions_by_type(ActionType::LateComponent).collect();
    assert_eq!(messages.len(), 1);
    assert_late_component(messages[0], work_target(&job), &product, 1, Some(12), 1);
    Ok(())
}

#[test]
fn on_time_operation_input_keeps_scheduled_completion() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let product = b.item("product");
    let part = b.item("part");
    b.buy(&product, 20);
    b.buy(&part, 20);
    let job = b.work_order(&product, 1, 0, 4, Some(4));
    let input = b.work_order_input(&job, &part, 1, 2);
    b.po(&part, 1, 2);
    let sale = b.sale(&product, 1, 4);
    let mut snapshot = b.build();
    let result = project(&snapshot)?;
    assert_dated(&result, &input, 2, false);
    assert_dated(&result, &sale, 4, false);
    assert!(result.actions.is_empty());

    snapshot.supplies[1].fixed_receipt_date = Some(day(1));
    snapshot.supplies[1].available_date = Some(day(1));
    assert_dated(&project(&snapshot)?, &sale, 4, false);
    Ok(())
}

#[test]
fn opening_stock_and_day_zero_receipt_delay_an_overdue_operation_equally() -> Result<(), PlanError>
{
    for from_stock in [false, true] {
        let mut b = SnapshotBuilder::default();
        let product = b.item("product");
        let part = b.item("part");
        b.buy(&product, 2);
        b.buy(&part, 2);
        let job = b.work_order(&product, 1, -1, 1, Some(1));
        let input = b.work_order_input(&job, &part, 1, -1);
        if from_stock {
            b.free_stock(&part, 1);
        } else {
            b.po(&part, 1, 0);
        }
        let sale = b.sale(&product, 1, 1);

        let result = project(&b.build())?;
        if from_stock {
            assert_eq!(only_peg(&result, &input).effective_avail_date, None);
            assert_coverage(requirement(&result, &input), [1, 0, 0], Some(0), false);
        } else {
            assert_dated(&result, &input, 0, true);
        }
        assert_dated(&result, &sale, 2, true);
    }
    Ok(())
}

#[test]
fn late_operation_input_shifts_completion_by_only_its_working_day_delay() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let product = b.item("product");
    let part = b.item("part");
    b.buy(&product, 20);
    b.buy(&part, 20);
    let job = b.work_order(&product, 1, 0, 4, Some(4));
    let input = b.work_order_input(&job, &part, 1, 2);
    b.po(&part, 1, 3);
    let sale = b.sale(&product, 1, 4);
    let mut snapshot = b.build();
    let result = project(&snapshot)?;
    assert_dated(&result, &input, 3, true);
    assert_dated(&result, &sale, 5, true);
    assert_late_component(
        &result.actions[0],
        work_target(&job),
        &product,
        4,
        Some(5),
        1,
    );

    // One working day moves Friday completion to Monday, then receiving takes Tuesday.
    snapshot.calendars[0].workday_mask = 0b001_1111;
    snapshot.supplies[0].gr_processing_days = 1;
    snapshot.supplies[0].available_date = Some(day(7));
    assert_dated(&project(&snapshot)?, &sale, 8, true);
    Ok(())
}

#[test]
fn later_on_time_input_does_not_hide_a_delayed_work_order() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let product = b.item("product");
    let motor = b.item("motor");
    let case = b.item("case");
    for item in [&product, &motor, &case] {
        b.buy(item, 20);
    }
    let job = b.work_order(&product, 1, 0, 4, Some(4));
    let first = b.work_order_input(&job, &motor, 1, 0);
    let second = b.work_order_input(&job, &case, 1, 3);
    b.po(&motor, 1, 2);
    b.po(&case, 1, 3);
    let sale = b.sale(&product, 1, 4);

    let result = project(&b.build())?;
    assert_dated(&result, &first, 2, true);
    assert_dated(&result, &second, 3, false);
    assert_dated(&result, &sale, 6, true);
    assert_eq!(result.actions.len(), 3);
    assert_eq!(result.actions_by_type(ActionType::RescheduleIn).count(), 2);
    assert_late_component(
        &result.actions[0],
        work_target(&job),
        &product,
        4,
        Some(6),
        1,
    );
    Ok(())
}

#[test]
fn unknown_duration_keeps_floor_only_through_attainable_start() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let product = b.item("product");
    let part = b.item("part");
    b.buy(&product, 20);
    b.buy(&part, 20);
    let job = b.work_order(&product, 1, 5, 10, None);
    b.work_order_input(&job, &part, 1, 5);
    b.po(&part, 1, 7);
    let sale = b.sale(&product, 1, 10);
    let mut snapshot = b.build();
    snapshot.calendars[0].workday_mask = 0b001_1111;

    // Saturday start rolls to Monday. Tuesday is too late even with a Thursday floor.
    assert_dated(&project(&snapshot)?, &sale, 10, false);
    snapshot.supplies[1].available_date = Some(day(8));
    assert_unknown(&project(&snapshot)?, &sale);
    Ok(())
}

#[test]
fn firm_planned_orders_use_frozen_floors_and_original_durations() -> Result<(), PlanError> {
    for order_type in [OrderType::Purchase, OrderType::Work, OrderType::Transfer] {
        let mut b = SnapshotBuilder::default();
        let weekdays = b.calendar(0b001_1111);
        let site = b.site(&weekdays);
        let dest = b.item("part");
        let input = if order_type == OrderType::Transfer {
            b.item_at("part", &site)
        } else {
            b.item("component")
        };
        b.buy(&dest, 30);
        b.buy(&input, 30);
        let firm = b.firm_planned_order(&dest, 1, 5, order_type);
        let sale = b.sale(&dest, 1, 6);
        if order_type != OrderType::Purchase {
            b.firm_planned_order_line(&firm, &input, 1, 1);
            b.po(&input, 1, 0);
        }
        let mut snapshot = b.build();
        let receipt = &mut snapshot.supplies[0];
        receipt.available_date = Some(day(6));
        receipt.start_date = Some(day(1));
        receipt.remaining_run_days = Some(2);
        receipt.gr_processing_days = 1;
        if order_type == OrderType::Transfer {
            receipt.src_site_location_id = Some(site);
        }
        let result = project(&snapshot)?;
        assert_eq!(only_peg(&result, &sale).supply, firm);
        assert_dated(&result, &sale, 6, false);
        assert_eq!(result.actions_by_type(ActionType::LateComponent).count(), 0);

        if order_type != OrderType::Purchase {
            // A one-day input delay still leaves room before the frozen floor.
            snapshot.supplies[1].fixed_receipt_date = Some(day(2));
            snapshot.supplies[1].available_date = Some(day(2));
            let within_floor = project(&snapshot)?;
            assert_dated(&within_floor, &sale, 6, false);
            assert_eq!(
                within_floor
                    .actions_by_type(ActionType::LateComponent)
                    .count(),
                0
            );
            snapshot.supplies[1].fixed_receipt_date = Some(day(5));
            snapshot.supplies[1].available_date = Some(day(5));
            // Work can start Saturday. Dispatch must wait until Monday.
            let completion = if order_type == OrderType::Transfer {
                10
            } else {
                8
            };
            let delayed = project(&snapshot)?;
            assert_dated(&delayed, &sale, completion, true);
            assert_eq!(delayed.actions.len(), 2);
            assert_eq!(delayed.actions_by_type(ActionType::RescheduleIn).count(), 1);
            assert_late_component(
                &delayed.actions[0],
                ActionTarget::FirmPlannedOrder(snapshot.supplies[0].id.clone()),
                &dest,
                6,
                Some(completion),
                1,
            );
        }
    }
    Ok(())
}

#[test]
fn overdue_work_order_with_stocked_input_keeps_a_date() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let product = b.item("product");
    let part = b.item("part");
    b.buy(&product, 1);
    b.buy(&part, 1);
    let job = b.work_order(&product, 1, -2, -1, Some(0));
    let input = b.work_order_input(&job, &part, 1, -2);
    let stock = b.free_stock(&part, 1);
    let sale = b.sale(&product, 1, 0);
    let lock = b.hard_allocation(&job, &sale, 1);
    let mut snapshot = b.build();
    // Extraction retains the nominal availability even for an overdue job.
    snapshot.supplies[0].available_date = Some(day(-1));
    snapshot.supplies[0].durable_key = "work:WO1".into();

    let result = project(&snapshot)?;
    assert_eq!(only_peg(&result, &input).supply, stock);
    let peg = only_peg(&result, &sale);
    assert_eq!(peg.supply, job);
    assert_eq!(peg.allocation_line_id, Some(lock));
    assert_eq!(peg.pegged_qty, 1.into());
    // The operation of one day waited two days for its part. The message stays.
    assert_dated(&result, &sale, 1, true);
    assert_eq!(result.actions.len(), 2);
    assert_eq!(result.actions[1].action_type, ActionType::RescheduleIn);
    assert_late_component(
        &result.actions[0],
        work_target(&job),
        &product,
        -1,
        Some(1),
        1,
    );
    assert_eq!(
        result.actions[0].reason,
        "Receipt work:WO1 for item product is overdue. It is expected on 2026-01-06."
    );
    Ok(())
}

#[test]
fn firm_planned_work_order_without_inputs_keeps_its_production_day() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("pump");
    let bom = b.bom(&item);
    b.make(&item, &bom, 1);
    let firm = b.firm_planned_order(&item, 1, 0, OrderType::Work);
    let sale = b.sale(&item, 1, 0);
    let mut snapshot = b.build();
    snapshot.supplies[0].start_date = Some(day(-1));
    snapshot.supplies[0].remaining_run_days = Some(1);

    let result = project(&snapshot)?;
    assert_eq!(only_peg(&result, &sale).supply, firm);
    assert_dated(&result, &sale, 1, true);
    assert_eq!(result.actions_by_type(ActionType::LateComponent).count(), 0);
    Ok(())
}

#[test]
fn work_without_inputs_respects_known_duration() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("part");
    b.buy(&item, 20);
    b.work_order(&item, 1, -2, 1, Some(10));
    b.po_release(&item, 1, -1);
    let first = b.sale(&item, 1, 1);
    let second = b.sale(&item, 1, 2);
    let mut snapshot = b.build();
    snapshot.calendars[0].workday_mask = 0b001_1111;
    snapshot.supplies[1].revised_eta_date = Some(day(4));
    snapshot.supplies[1].gr_processing_days = 1;
    let result = project(&snapshot)?;
    // Ten working days from Monday D0 finish on Monday D14.
    assert_dated(&result, &first, 14, true);
    assert_dated(&result, &second, 7, true);
    assert_eq!(result.actions_by_type(ActionType::LateComponent).count(), 0);

    snapshot.supplies[0].remaining_run_days = None;
    assert_dated(&project(&snapshot)?, &first, 1, false);
    Ok(())
}

#[test]
fn one_missing_unit_makes_planned_job_and_its_peg_unknown() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let parent = b.item("assembly");
    let child = b.item("child");
    let bom = b.bom(&parent);
    b.component(&bom, &child, 10);
    b.make(&parent, &bom, 3);
    b.po(&child, 9, 4);
    let sale = b.sale(&parent, 1, 1);
    let mut snapshot = b.build();
    snapshot.policies[1].planning_method = PlanningMethod::None;
    let result = project(&snapshot)?;
    let job = &result.planned_orders[0];
    let input = DemandRef::PlannedWorkOrder(job.id);
    assert_eq!(requirement(&result, &input).required_qty, 10.into());
    let peg = only_peg(&result, &input);
    assert_eq!(peg.pegged_qty, 9.into());
    assert_eq!(peg.effective_avail_date, Some(day(4)));
    assert!(!peg.supply_uncertain);
    assert_eq!(requirement(&result, &input).projected_coverage_date, None);
    assert_eq!(job.projected_available_date, None);
    assert_unknown(&result, &sale);
    let messages: Vec<_> = result.actions_by_type(ActionType::LateComponent).collect();
    assert_eq!(messages.len(), 1);
    assert_late_component(
        messages[0],
        ActionTarget::PlannedOrder(job.id),
        &parent,
        3,
        None,
        1,
    );
    Ok(())
}

#[test]
fn one_uncertain_hard_unit_invalidates_otherwise_dated_coverage() -> Result<(), PlanError> {
    for blocked in [true, false] {
        let mut b = SnapshotBuilder::default();
        let parent = b.item("assembly");
        let child = b.item("child");
        b.buy(&parent, 20);
        b.buy(&child, 20);
        let job = b.work_order(&parent, 1, 0, 2, Some(2));
        let input = b.work_order_input(&job, &child, 2, 0);
        let locked = if blocked {
            b.blocked_inventory(&child, 1)
        } else {
            b.undated_po(&child, 1)
        };
        b.hard_allocation(&locked, &input, 1);
        b.po(&child, 1, 3);
        let sale = b.sale(&parent, 1, 2);
        let result = project(&b.build())?;
        let row = requirement(&result, &input);
        let pegs: Vec<_> = result.pegs(row.id).collect();
        assert_eq!(pegs.len(), 2);
        assert_eq!(pegs[0].supply, locked);
        assert!(pegs[0].supply_uncertain);
        assert_eq!(pegs[0].effective_avail_date, None);
        assert_eq!(pegs[1].effective_avail_date, Some(day(3)));
        assert_eq!(row.projected_coverage_date, None);
        assert_unknown(&result, &sale);
        let messages: Vec<_> = result.actions_by_type(ActionType::LateComponent).collect();
        assert_eq!(messages.len(), 1);
        assert_late_component(messages[0], work_target(&job), &parent, 2, None, 1);
    }
    Ok(())
}

#[test]
fn expanded_phantom_passes_leaf_delay_and_held_phantom_blocks() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let product = b.item("assembly");
    let kit = b.item("kit");
    let leaf = b.item("leaf");
    let bom = b.bom(&product);
    b.component(&bom, &kit, 1);
    b.make(&product, &bom, 2);
    let parts = b.bom(&kit);
    b.component(&parts, &leaf, 1);
    b.make(&kit, &parts, 20);
    b.buy(&leaf, 20);
    b.po(&leaf, 1, 3);
    let sale = b.sale(&product, 1, 2);
    let mut snapshot = b.build();
    snapshot.policies[1].phantom = true;
    let result = project(&snapshot)?;
    assert_eq!(result.requirements[1].node, kit);
    assert_coverage(&result.requirements[1], [0, 1, 0], Some(3), true);
    assert_eq!(result.requirements[2].projected_coverage_date, Some(day(3)));
    assert_dated(&result, &sale, 5, true);

    snapshot.policies[1].requires_engineering_def = true;
    let held = project(&snapshot)?;
    assert_unknown(&held, &sale);
    assert_coverage(&held.requirements[1], [0, 0, 1], None, true);
    Ok(())
}

#[test]
fn row_10_existing_jobs_follow_assignments_even_when_all_routes_now_buy() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let a = b.item("a");
    let b_node = b.item("b");
    let c = b.item("c");
    let raw = b.item("raw");
    for item in [&a, &b_node, &c, &raw] {
        b.buy(item, 20);
    }
    let top = b.work_order(&a, 1, 3, 6, Some(3));
    let middle = b.work_order(&b_node, 1, 1, 3, Some(2));
    let bottom = b.work_order(&c, 1, -2, 1, Some(1));
    let first = b.work_order_input(&top, &b_node, 1, 3);
    let second = b.work_order_input(&middle, &c, 1, 1);
    let last = b.work_order_input(&bottom, &raw, 3, 0);
    b.free_stock(&raw, 1);
    b.po(&raw, 1, 4);
    b.po_release(&raw, 1, 2);
    let sale = b.sale(&a, 1, 6);
    let mut snapshot = b.build();
    let result = project(&snapshot)?;
    assert_eq!(
        requirement(&result, &last).projected_coverage_date,
        Some(day(4))
    );
    assert_dated(&result, &second, 5, true);
    assert_dated(&result, &first, 7, true);
    assert_dated(&result, &sale, 10, true);

    snapshot.supplies.rotate_left(2);
    snapshot.demands.reverse();
    snapshot.policies.rotate_right(1);
    snapshot.sources.reverse();
    assert_eq!(project(&snapshot)?, result);
    Ok(())
}

#[test]
fn row_10_both_historical_jobs_and_customers_follow_c_in_all_node_orders() -> Result<(), PlanError>
{
    // All routes buy, so renaming the items selects each of the six graph orders.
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
        let top = builder.work_order(&a, 3, 2, 5, Some(3));
        let middle = builder.work_order(&b, 7, 0, 2, Some(2));
        let need_b = builder.work_order_input(&top, &b, 3, 2);
        let need_c = builder.work_order_input(&middle, &c, 7, 0);
        builder.po(&c, 7, 4);
        let sale_a = builder.sale(&a, 3, 5);
        let sale_b = builder.sale(&b, 4, 2);
        let mut snapshot = builder.build();

        let result = project(&snapshot)?;
        assert!(result.planned_orders.is_empty());
        assert_eq!(only_peg(&result, &sale_a).supply, top);
        assert_eq!(only_peg(&result, &sale_b).supply, middle);
        assert_dated(&result, &need_c, 4, true);
        assert_dated(&result, &need_b, 6, true);
        assert_dated(&result, &sale_b, 6, true);
        assert_dated(&result, &sale_a, 9, true);
        // Supply key order is the reverse of the order in which the jobs finish DFS.
        assert_eq!(result.actions.len(), 5);
        assert_eq!(result.actions_by_type(ActionType::RescheduleIn).count(), 3);
        assert_late_component(&result.actions[0], work_target(&top), &a, 5, Some(9), 3);
        assert_late_component(&result.actions[1], work_target(&middle), &b, 2, Some(6), 7);

        snapshot.supplies.reverse();
        snapshot.demands.rotate_left(1);
        snapshot.sources.reverse();
        snapshot.policies.rotate_right(1);
        assert_eq!(project(&snapshot)?, result);
    }
    Ok(())
}

#[test]
fn row_10_actual_cycle_makes_every_member_and_consumer_unknown_in_any_order()
-> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let a = b.item("assembly");
    let part = b.item("part");
    b.buy(&a, 20);
    b.buy(&part, 20);
    let first = b.work_order(&a, 2, 0, 2, Some(2));
    let second = b.work_order(&part, 2, 0, 1, Some(1));
    let one = b.work_order_input(&first, &part, 1, 0);
    let two = b.work_order_input(&second, &a, 1, 0);
    let sale = b.sale(&a, 1, 2);
    let other_sale = b.sale(&part, 1, 1);
    let mut snapshot = b.build();
    let expected = project(&snapshot)?;
    for demand in [one, two, sale, other_sale] {
        assert_unknown(&expected, &demand);
    }
    assert_eq!(expected.actions.len(), 2);
    assert_cycle(&expected.actions[0], work_target(&first), &a);
    assert_late_component(
        &expected.actions[1],
        work_target(&second),
        &part,
        1,
        None,
        2,
    );
    // Both supply orders and all 24 permutations of the four demands.
    for _ in 0..2 {
        snapshot.supplies.reverse();
        for _ in 0..4 {
            snapshot.demands.rotate_left(1);
            for _ in 0..3 {
                snapshot.demands[..3].rotate_left(1);
                for _ in 0..2 {
                    snapshot.demands.swap(0, 1);
                    assert_eq!(project(&snapshot)?, expected);
                }
            }
        }
    }
    // Reverse the order of the job numbers relative to the external IDs.
    // The business key determines which member receives the cycle message.
    snapshot.supplies[0].durable_key = "job-b".into();
    snapshot.supplies[1].durable_key = "job-a".into();
    assert_cycle(&project(&snapshot)?.actions[0], work_target(&second), &part);
    Ok(())
}

#[test]
fn three_job_cycle_reached_through_a_downstream_job_reports_once() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let product = b.item("product");
    let frame = b.item("frame");
    let hinge = b.item("hinge");
    let bracket = b.item("bracket");
    for node in [&product, &frame, &hinge, &bracket] {
        b.buy(node, 20);
    }
    // The downstream consumer sorts first and enters the cycle at the frame.
    let consumer = b.work_order(&product, 1, 2, 4, Some(2));
    let first = b.work_order(&frame, 3, 0, 2, Some(2));
    let second = b.work_order(&hinge, 1, 0, 1, Some(1));
    let third = b.work_order(&bracket, 1, 0, 1, Some(1));
    let downstream = b.work_order_input(&consumer, &frame, 1, 2);
    let one = b.work_order_input(&first, &hinge, 1, 0);
    let two = b.work_order_input(&second, &bracket, 1, 0);
    let three = b.work_order_input(&third, &frame, 2, 0);
    // Two reservations traverse the same closing edge.
    b.hard_allocation(&first, &three, 1);
    b.hard_allocation(&first, &three, 1);
    let sale = b.sale(&product, 1, 4);
    let mut snapshot = b.build();
    let result = project(&snapshot)?;
    for demand in [sale, downstream, one, two] {
        assert_unknown(&result, &demand);
    }
    let row = requirement(&result, &three);
    assert_eq!(row.projected_coverage_date, None);
    assert_eq!(result.pegs(row.id).count(), 2);
    assert!(result.pegs(row.id).all(|p| p.supply_uncertain));
    assert_eq!(result.actions.len(), 4);
    assert_cycle(&result.actions[0], work_target(&first), &frame);
    assert_late_component(
        &result.actions[1],
        work_target(&consumer),
        &product,
        4,
        None,
        1,
    );
    assert_late_component(&result.actions[2], work_target(&second), &hinge, 1, None, 1);
    assert_late_component(
        &result.actions[3],
        work_target(&third),
        &bracket,
        1,
        None,
        1,
    );

    snapshot.supplies.rotate_left(1);
    snapshot.demands.reverse();
    snapshot.hard_allocations.reverse();
    assert_eq!(project(&snapshot)?, result);
    Ok(())
}

#[test]
fn independent_transfer_and_firm_planned_order_cycles_report_in_supply_order()
-> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let daily = b.calendar(127);
    let site = b.site(&daily);
    let here = b.item("gear");
    let there = b.item_at("gear", &site);
    let motor = b.item("motor");
    let rotor = b.item("rotor");
    for node in [&here, &there, &motor, &rotor] {
        b.buy(node, 20);
    }
    let first = b.firm_planned_order(&motor, 1, 2, OrderType::Work);
    let second = b.firm_planned_order(&rotor, 1, 3, OrderType::Work);
    b.firm_planned_order_line(&first, &rotor, 1, 0);
    b.firm_planned_order_line(&second, &motor, 1, 0);
    b.transfer_awaiting_dispatch("in", &here, &site, 1, 0, 2);
    b.transfer_awaiting_dispatch("out", &there, &here.site_location_id, 1, 0, 3);
    let mut snapshot = b.build();
    let result = project(&snapshot)?;
    for demand in &snapshot.demands {
        assert_unknown(&result, &demand.demand);
    }
    assert_eq!(result.actions.len(), 4);
    assert_cycle(
        &result.actions[0],
        ActionTarget::TransferAwaitingDispatch(snapshot.supplies[2].id.clone()),
        &here,
    );
    assert_cycle(
        &result.actions[1],
        ActionTarget::FirmPlannedOrder(snapshot.supplies[0].id.clone()),
        &motor,
    );
    assert_late_component(
        &result.actions[2],
        ActionTarget::TransferAwaitingDispatch(snapshot.supplies[3].id.clone()),
        &there,
        3,
        None,
        1,
    );
    assert_late_component(
        &result.actions[3],
        ActionTarget::FirmPlannedOrder(snapshot.supplies[1].id.clone()),
        &rotor,
        3,
        None,
        1,
    );

    snapshot.supplies.reverse();
    snapshot.demands.rotate_left(2);
    snapshot.sites.reverse();
    snapshot.policies.reverse();
    assert_eq!(project(&snapshot)?, result);
    Ok(())
}

#[test]
fn planned_lot_in_a_cycle_makes_mixed_customer_coverage_unknown() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let product = b.item("product");
    let assembly = b.item("assembly");
    let part = b.item("part");
    b.buy(&product, 20);
    let bom = b.bom(&assembly);
    b.component(&bom, &part, 1);
    b.make(&assembly, &bom, 1);
    b.buy(&part, 20);
    // The first job reaches the planned lot before the second job does.
    let consumer = b.work_order(&product, 1, 2, 3, Some(1));
    let producer = b.work_order(&part, 2, 0, 1, Some(1));
    b.work_order_input(&consumer, &assembly, 1, 2);
    b.work_order_input(&producer, &assembly, 1, 2);
    b.po(&product, 9, 1);
    let sale = b.sale(&product, 10, 3);
    let mut snapshot = b.build();
    snapshot.sources[1].min_order_qty = 2.into();
    let result = project(&snapshot)?;
    let [lot] = result.planned_orders.as_slice() else {
        unreachable!("expected one shared assembly lot");
    };
    assert_eq!(lot.projected_available_date, None);
    assert_eq!(result.actions.len(), 4);
    assert_eq!(result.actions_by_type(ActionType::RescheduleOut).count(), 1);
    assert_cycle(
        &result.actions[0],
        ActionTarget::PlannedOrder(lot.id),
        &assembly,
    );
    assert_late_component(
        &result.actions[1],
        work_target(&consumer),
        &product,
        3,
        None,
        1,
    );
    assert_late_component(
        &result.actions[2],
        work_target(&producer),
        &part,
        1,
        None,
        2,
    );

    let row = requirement(&result, &sale);
    let pegs: Vec<_> = result.pegs(row.id).collect();
    assert_eq!(pegs.len(), 2);
    assert_eq!(pegs[0].pegged_qty, 9.into());
    assert_eq!(pegs[0].effective_avail_date, Some(day(1)));
    assert!(!pegs[0].supply_uncertain);
    assert_eq!(pegs[1].pegged_qty, 1.into());
    assert!(pegs[1].supply_uncertain);
    assert_eq!(row.projected_coverage_date, None);
    Ok(())
}

#[test]
fn interleaved_assignments_keep_ledger_order_across_empty_and_phantom_rows() -> Result<(), PlanError>
{
    use crate::{PeggingType, PlannedOrderId, ReqId};
    let mut pegs = crate::pages::Pages::new();
    let mut keys = std::collections::BTreeSet::new();
    let soft = |id| Pegging {
        requirement_id: ReqId(id),
        pegging_type: PeggingType::Soft,
        allocation_line_id: None,
        supply: SupplyRef::Planned(PlannedOrderId(1)),
        effective_avail_date: None,
        supply_uncertain: false,
        pegged_qty: 1.into(),
        late: false,
    };
    let hard = Pegging {
        pegging_type: PeggingType::Hard,
        supply: SupplyRef::HardInventory {
            inventory_id: crate::ExtKey("stock".into()),
        },
        allocation_line_id: Some(crate::ExtKey("line".into())),
        ..soft(1)
    };
    for _ in 0..65_534 {
        pegs.push(crate::compact::Peg::new(soft(5), &mut keys));
    }
    for p in [hard.clone(), soft(4), soft(1), soft(4), soft(4)] {
        pegs.push(crate::compact::Peg::new(p, &mut keys));
    }
    let assignments = super::AssignmentIndex::build(
        vec![
            Some(2.into()),
            None,
            Some(5.into()),
            Some(4.into()),
            Some(65_534.into()),
        ],
        &pegs,
    )?;
    let [first, second] = *assignments.stock(0).pegs else {
        unreachable!("expected both assignments across the page boundary")
    };
    assert_eq!(Pegging::from(pegs[first].view()), hard);
    assert_eq!(Pegging::from(pegs[second].view()), soft(1));
    assert!(assignments.get(1).is_none());
    assert!(assignments.stock(2).pegs.is_empty());
    let last = assignments.stock(3);
    assert_eq!(last.pegs, [65_535, 65_537, 65_538]);
    assert_eq!(last.unassigned, 1.into());
    Ok(())
}

#[test]
fn identical_split_dates_can_project_to_different_days() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let parent = b.item("assembly");
    let part = b.item("part");
    let bom = b.bom(&parent);
    b.make(&parent, &bom, 1);
    b.component(&bom, &part, 1);
    b.buy(&part, 5);
    b.free_stock(&part, 1);
    b.sale(&parent, 2, 2);
    let mut snapshot = b.build();
    snapshot.sources[0].max_order_qty = Some(1.into());
    let result = project(&snapshot)?;
    let [first, second, _] = result.planned_orders.as_slice() else {
        unreachable!("expected two jobs and a purchase");
    };
    assert_eq!(first.available_date, second.available_date);
    assert_eq!(first.projected_available_date, Some(day(2)));
    assert_eq!(second.projected_available_date, Some(day(6)));
    Ok(())
}

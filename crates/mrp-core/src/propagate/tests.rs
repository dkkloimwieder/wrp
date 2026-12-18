use crate::{
    DemandRef, OrderType, Pegging, PlanError, PlanningMethod, PlanningResult, PlanningSnapshot,
    Requirement,
    fixture::{SnapshotBuilder, day},
    graph, net,
    schedule::CalendarIndex,
    validate,
};

fn project(snapshot: &PlanningSnapshot) -> Result<PlanningResult, PlanError> {
    validate(snapshot)?;
    let calendars = CalendarIndex::new(snapshot)?;
    let mut result = net::run(snapshot, &graph::build(snapshot)?, &calendars)?;
    super::run(snapshot, &calendars, &mut result)?;
    Ok(result)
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
    assert_eq!(peg.is_late, late);
    assert_eq!(
        requirement(result, demand).projected_coverage_date,
        Some(day(date))
    );
}

fn assert_unknown(result: &PlanningResult, demand: &DemandRef) {
    let peg = only_peg(result, demand);
    assert!(peg.supply_uncertain);
    assert_eq!(peg.effective_avail_date, None);
    assert!(!peg.is_late);
    assert_eq!(requirement(result, demand).projected_coverage_date, None);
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
            unreachable!("expected only the assembly proposal");
        };
        assert_eq!(job.required_release_date, day(-3));
        assert_eq!(job.release_date, day(0));
        let input = DemandRef::PlannedWorkOrder(job.id);
        assert_eq!(requirement(&result, &input).need_date, day(0));
        assert_eq!(job.available_date, day(5));
        assert_eq!(job.projected_available_date, Some(day(completion)));
        assert_dated(&result, &sale, completion, true);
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
    }
    let stock = only_peg(&result, &third);
    assert_eq!(stock.effective_avail_date, None);
    assert!(!stock.supply_uncertain && !stock.is_late);
    assert_eq!(
        requirement(&result, &third).projected_coverage_date,
        Some(day(0))
    );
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
        assert_eq!(peg.allocation_kind, crate::AllocationKind::Hard);
        assert_eq!(peg.allocation_line_id.as_ref(), Some(&allocation));
        assert_eq!(peg.pegged_qty, qty.into());
        assert_eq!(peg.effective_avail_date, Some(day(date)));
        assert_eq!(peg.is_late, late);
    }
    assert_eq!(row.projected_coverage_date, Some(day(9)));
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

    snapshot.opening_stock.retain(|stock| stock.node != case);
    assert_dated(&project(&snapshot)?, &sale, 9, true);
    snapshot.supplies[0].revised_eta = Some(day(12));
    assert_dated(&project(&snapshot)?, &sale, 12, true);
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
fn commitments_use_frozen_floors_and_original_durations() -> Result<(), PlanError> {
    for kind in [OrderType::Purchase, OrderType::Work, OrderType::Transfer] {
        let mut b = SnapshotBuilder::default();
        let weekdays = b.calendar(0b001_1111);
        let site = b.site(&weekdays);
        let dest = b.item("part");
        let input = if kind == OrderType::Transfer {
            b.item_at("part", &site)
        } else {
            b.item("component")
        };
        b.buy(&dest, 30);
        b.buy(&input, 30);
        let firm = b.commitment(&dest, 1, 5, kind);
        let sale = b.sale(&dest, 1, 6);
        if kind != OrderType::Purchase {
            b.commitment_line(&firm, &input, 1, 1);
            b.po(&input, 1, 0);
        }
        let mut snapshot = b.build();
        let receipt = &mut snapshot.supplies[0];
        receipt.available_date = Some(day(6));
        receipt.start_date = Some(day(1));
        receipt.remaining_run_days = Some(2);
        receipt.gr_processing_days = 1;
        if kind == OrderType::Transfer {
            receipt.src_site_location_id = Some(site);
        }
        let result = project(&snapshot)?;
        assert_eq!(only_peg(&result, &sale).supply, firm);
        assert_dated(&result, &sale, 6, false);

        if kind != OrderType::Purchase {
            snapshot.supplies[1].available_date = Some(day(5));
            // Work can start Saturday. Dispatch must wait until Monday.
            let completion = if kind == OrderType::Transfer { 10 } else { 8 };
            assert_dated(&project(&snapshot)?, &sale, completion, true);
        }
    }
    Ok(())
}

#[test]
fn no_inputs_anchor_at_netting_date_including_revised_eta_and_gr() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("part");
    b.buy(&item, 20);
    b.work_order(&item, 1, -2, 1, Some(10));
    b.po_release(&item, 1, -1);
    let first = b.sale(&item, 1, 1);
    let second = b.sale(&item, 1, 2);
    let mut snapshot = b.build();
    snapshot.calendars[0].workday_mask = 0b001_1111;
    snapshot.supplies[1].revised_eta = Some(day(4));
    snapshot.supplies[1].gr_processing_days = 1;
    let result = project(&snapshot)?;
    assert_dated(&result, &first, 1, false);
    assert_dated(&result, &second, 7, true);
    Ok(())
}

#[test]
fn one_missing_unit_makes_planned_job_and_its_peg_unknown() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let parent = b.item("assembly");
    let child = b.item("child");
    let bom = b.bom(&parent);
    b.component(&bom, &child, 2);
    b.make(&parent, &bom, 3);
    b.po(&child, 1, 4);
    let sale = b.sale(&parent, 1, 1);
    let mut snapshot = b.build();
    snapshot.policies[1].planning_method = PlanningMethod::None;
    let result = project(&snapshot)?;
    let job = &result.planned_orders[0];
    let input = DemandRef::PlannedWorkOrder(job.id);
    assert_eq!(only_peg(&result, &input).effective_avail_date, Some(day(4)));
    assert_eq!(requirement(&result, &input).projected_coverage_date, None);
    assert_eq!(job.projected_available_date, None);
    assert_unknown(&result, &sale);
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
            b.po(&child, 1, -1)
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
    assert_eq!(result.requirements[1].projected_coverage_date, None);
    assert_eq!(result.requirements[2].projected_coverage_date, Some(day(3)));
    assert_dated(&result, &sale, 5, true);

    snapshot.policies[1].requires_engineering_def = true;
    assert_unknown(&project(&snapshot)?, &sale);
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
fn row_10_actual_cycle_makes_every_member_and_consumer_unknown_in_any_order()
-> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let a = b.item("a");
    let part = b.item("b");
    b.buy(&a, 20);
    b.buy(&part, 20);
    let first = b.work_order(&a, 2, 0, 2, Some(2));
    let second = b.work_order(&part, 1, 0, 1, Some(1));
    let one = b.work_order_input(&first, &part, 1, 0);
    let two = b.work_order_input(&second, &a, 1, 0);
    let sale = b.sale(&a, 1, 2);
    let mut snapshot = b.build();
    let expected = project(&snapshot)?;
    for demand in [one, two, sale] {
        assert_unknown(&expected, &demand);
    }
    for _ in 0..2 {
        snapshot.supplies.reverse();
        for _ in 0..2 {
            snapshot.demands.reverse();
            for _ in 0..3 {
                snapshot.demands.rotate_left(1);
                assert_eq!(project(&snapshot)?, expected);
            }
        }
    }
    Ok(())
}

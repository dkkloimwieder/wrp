//! One small case for each rule of the plan by date and of the history.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use mrp_core::fixture::{SnapshotBuilder, day};
use mrp_core::{
    ActionType, CapacityDay, CapacityInput, CapacityOperation, EarlyPart, LotGroup, LotOrigin,
    LotSizingRule, OrderType, PastGroup, PastOrder, PlanHistory, PlanningSnapshot, PoolNodeKey,
    ReleasedOperation, SupplyRef, SupplyType, TriggerType, WorkCenterCapacity, plan, plan_compact,
};
use rust_decimal::Decimal;

use super::plant::key;

const HOUR: i64 = 3600;

/// Adds a station with eight hours on each day and a rate of one unit in one hour.
pub fn hours(s: &mut PlanningSnapshot) {
    let mut c = CapacityInput::default();
    let day = CapacityDay {
        station_s: 8 * HOUR,
        bucket_s: 8 * HOUR,
    };
    c.work_centers.insert(
        key("M"),
        WorkCenterCapacity {
            number: "Mill".into(),
            unlimited: false,
            weekly: [day; 7],
            dates: BTreeMap::new(),
        },
    );
    for bom in &s.boms {
        let operation = CapacityOperation {
            bom_operation_id: key(&format!("op {}", bom.id.0)),
            work_center_id: key("M"),
            setup_s: Decimal::ZERO,
            run_rate: Decimal::ONE,
        };
        c.routes.insert(bom.id.clone(), vec![operation]);
    }
    s.capacity = Some(c);
}

/// A pump with a lead time of 12 days that needs one hour of work, and its sales.
pub fn pumps(sales: &[(i32, i32)]) -> (PlanningSnapshot, PoolNodeKey) {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let bom = b.bom(&pump);
    b.make(&pump, &bom, 12);
    for &(units, due) in sales {
        b.sale(&pump, units, due);
    }
    let mut s = b.build();
    hours(&mut s);
    s.history = Some(PlanHistory::default());
    (s, pump)
}

/// A motor that takes three days to buy, and its sales.
pub fn motors(sales: &[(i32, i32)], combine_days: u32) -> (PlanningSnapshot, PoolNodeKey) {
    let mut b = SnapshotBuilder::default();
    let motor = b.item("motor");
    b.buy(&motor, 3);
    for &(units, due) in sales {
        b.sale(&motor, units, due);
    }
    let mut s = b.build();
    s.capacity = Some(CapacityInput::default());
    s.policies[0].combine_days = combine_days;
    s.history = Some(PlanHistory::default());
    (s, motor)
}

/// A purchase of an earlier plan. Early units are in stock before the plan date.
pub struct Purchase {
    pub ordered: i32,
    pub early: i32,
    /// Plan date, first day and end of the group.
    pub dates: (i32, i32, i32),
}

pub fn add(s: &mut PlanningSnapshot, node: &PoolNodeKey, order: &Purchase) {
    let (plan_date, first_day, end) = order.dates;
    let group = LotGroup {
        first_day: day(first_day),
        end: Some(day(end)),
        trigger_type: TriggerType::MrpShortage,
    };
    let mut b = SnapshotBuilder::default();
    b.item(&node.item_id.0);
    let supply = b.po(node, order.ordered.max(1), plan_date);
    if order.ordered > 0 {
        s.supplies.extend(b.build().supplies);
    }
    if order.early > 0 {
        let mut b = SnapshotBuilder::default();
        b.item(&node.item_id.0);
        b.free_stock(node, order.early);
        s.opening_stock.extend(b.build().opening_stock);
    }
    let history = s.history.as_mut().unwrap();
    history.groups.push(PastGroup {
        node: node.clone(),
        group,
    });
    history.orders.push(PastOrder {
        supply,
        node: node.clone(),
        origin: LotOrigin {
            plan_date: day(plan_date),
            plan_release: day(plan_date - 3),
            group,
            number: 1,
            priority: 0,
            refill_rank: false,
            available_date: None,
        },
        release_date: day(plan_date - 3),
        open_parts: Vec::new(),
        early_units: order.early.into(),
        early_parts: Vec::new(),
    });
}

/// Adds a closed job for a pump that took motors early.
///
/// The dates are the release of its plan and its real release.
pub fn add_closed_job(s: &mut PlanningSnapshot, part: &PoolNodeKey, units: i32, dates: (i32, i32)) {
    let (plan_release, release) = dates;
    s.history.as_mut().unwrap().orders.push(PastOrder {
        supply: SupplyRef::External {
            supply_type: SupplyType::WorkOrder,
            id: key("closed job"),
        },
        node: PoolNodeKey {
            item_id: key("pump"),
            ..part.clone()
        },
        origin: LotOrigin {
            plan_date: day(plan_release + 1),
            plan_release: day(plan_release),
            group: LotGroup {
                first_day: day(plan_release + 1),
                end: Some(day(plan_release + 2)),
                trigger_type: TriggerType::MrpShortage,
            },
            number: 1,
            priority: 0,
            refill_rank: false,
            available_date: None,
        },
        release_date: day(release),
        open_parts: Vec::new(),
        early_units: Decimal::ZERO,
        early_parts: vec![EarlyPart {
            node: part.clone(),
            line_path: vec!["10".into()],
            quantity: units.into(),
        }],
    });
}

/// Quantity, release and receipt of each new lot.
pub fn new_lots(s: &PlanningSnapshot) -> Vec<(Decimal, NaiveDate, NaiveDate)> {
    let result = plan(s).unwrap();
    let rows = result.planned_orders.iter();
    rows.map(|o| (o.quantity, o.release_date, o.receipt_date))
        .collect()
}

pub fn lot(units: i32, release: i32, receipt: i32) -> (Decimal, NaiveDate, NaiveDate) {
    (units.into(), day(release), day(receipt))
}

#[test]
fn a_lead_time_that_is_too_long_moves_no_release() {
    let (s, _) = pumps(&[(8, 10)]);
    assert_eq!(new_lots(&s), [lot(8, 9, 10)]);
    let result = plan_compact(&s).unwrap();
    let origin = result.lot_origin(mrp_core::PlannedOrderId(1)).unwrap();
    assert_eq!((origin.plan_release, origin.plan_date), (day(9), day(10)));
}

#[test]
fn the_source_choice_uses_the_hours_and_not_the_lead_time() {
    let (mut s, pump) = pumps(&[(8, 10)]);
    let mut b = SnapshotBuilder::default();
    b.item("pump");
    b.buy(&pump, 2);
    let mut vendor = b.build().sources.remove(0);
    vendor.id = key("vendor source");
    vendor.priority = 2;
    s.sources.push(vendor);
    // By its lead time of 12 days, the pump would be late and the vendor on time.
    assert_eq!(
        plan(&s).unwrap().planned_orders[0].order_type,
        OrderType::Work
    );
}

#[test]
fn two_needs_of_one_day_are_one_group_with_two_numbers() {
    let (s, _) = motors(&[(16, 10), (10, 10), (5, 11)], 0);
    let result = plan_compact(&s).unwrap();
    let rows: Vec<_> = result
        .planned_orders()
        .map(|o| {
            let origin = result.lot_origin(o.id).unwrap();
            assert_eq!(o.split_index, 1);
            (
                result.lot_group_id(o.id).unwrap().0,
                origin.number,
                origin.group.end,
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            (1, 1, Some(day(11))),
            (1, 2, Some(day(11))),
            (2, 1, Some(day(12)))
        ]
    );
}

#[test]
fn parts_of_a_refill_keep_their_rank_after_the_release() {
    // The part has one unit for two parents of day 9: a sale and a refill.
    let mut b = SnapshotBuilder::default();
    let (part, a, z) = (b.item("part"), b.item("a"), b.item("z"));
    b.buy(&part, 3);
    for (item, sold) in [(&a, false), (&z, true)] {
        let bom = b.bom(item);
        b.component(&bom, &part, 1);
        b.make(item, &bom, 1);
        b.sale(item, 1, 10);
        if !sold {
            b.free_stock(item, 1);
        }
    }
    let mut s = b.build();
    s.policies[1].safety_stock_qty = Decimal::ONE;
    s.capacity = Some(CapacityInput::default());
    s.history = Some(PlanHistory::default());
    let result = plan_compact(&s).unwrap();
    for order in result.planned_orders() {
        let origin = result.lot_origin(order.id).unwrap();
        assert_eq!(origin.refill_rank, order.node == &a, "{order:?}");
    }
}

#[test]
fn without_a_history_a_real_order_keeps_the_need_of_its_receipt_date() {
    // Each pump lot fills one day, so the three lots need their motors on days 7, 8 and 9.
    // Without the hours, all three lots need them on day 9.
    let mut b = SnapshotBuilder::default();
    let (pump, motor) = (b.item("pump"), b.item("motor"));
    let bom = b.bom(&pump);
    b.component(&bom, &motor, 1);
    b.make(&pump, &bom, 1);
    b.buy(&motor, 3);
    b.sale(&pump, 24, 10);
    let mut s = b.build();
    for source in &mut s.sources {
        source.max_order_qty = Some(8.into());
    }
    hours(&mut s);
    let motors = |s: &PlanningSnapshot| {
        let mut lots = new_lots(s);
        lots.retain(|(_, release, receipt)| (*receipt - *release).num_days() == 3);
        lots.sort_unstable();
        lots
    };
    assert_eq!(motors(&s), [lot(8, 4, 7), lot(8, 5, 8), lot(8, 6, 9)]);

    // A person orders the first lot. The plan of the other lots stays.
    let mut b = SnapshotBuilder::default();
    b.item("motor");
    let order = b.po(&motor, 8, 7);
    s.supplies = b.build().supplies;
    assert_eq!(motors(&s), [lot(8, 5, 8), lot(8, 6, 9)]);
    let result = plan(&s).unwrap();
    let peg = result.peggings.iter().find(|peg| peg.supply == order);
    let need = peg.unwrap().requirement_id;
    let row = result.requirements.iter().find(|row| row.id == need);
    assert_eq!(row.unwrap().need_date, day(7));
}

#[test]
fn a_group_with_too_few_units_does_not_move_the_next_group() {
    let sales = [(10, 15), (10, 18), (10, 25)];
    let order = Purchase {
        ordered: 0,
        early: 8,
        dates: (10, 10, 16),
    };
    let (mut s, motor) = motors(&sales, 7);
    s.snapshot_date = day(11);
    add(&mut s, &motor, &order);
    // Two units are missing for day 15. The next groups start on days 18 and 25.
    assert_eq!(
        new_lots(&s),
        [lot(2, 12, 15), lot(10, 15, 18), lot(10, 22, 25)]
    );
    // Without the end of the group, the missing units take the need of day 18.
    s.history.as_mut().unwrap().groups.clear();
    assert_eq!(new_lots(&s), [lot(12, 12, 15), lot(10, 22, 25)]);
}

#[test]
fn early_units_wait_for_their_need_unless_nobody_needs_them() {
    let early = |units| Purchase {
        ordered: 0,
        early: units,
        dates: (20, 20, 21),
    };
    for (sales, units, minimum, expected) in [
        // Thirty early units serve the sale of ten on day 20. Twenty units are free.
        (&[(10, 20), (10, 12)][..], 30, 30, vec![]),
        // The sale of day 20 is canceled.
        (&[(10, 12)], 10, 0, vec![]),
        // Both sales need their units, so the early ones stay for day 20.
        (&[(10, 20), (10, 12)], 10, 0, vec![lot(10, 9, 12)]),
    ] {
        let (mut s, motor) = motors(sales, 0);
        s.snapshot_date = day(8);
        s.sources[0].min_order_qty = minimum.into();
        add(&mut s, &motor, &early(units));
        assert_eq!(new_lots(&s), expected, "{sales:?}, {units} early units");
    }
}

#[test]
fn early_parts_do_not_change_the_order_for_another_need() {
    // A job for day 20 took ten motors early that were for the sale of day 12.
    let (mut s, motor) = motors(&[(10, 12)], 0);
    s.snapshot_date = day(8);
    add(
        &mut s,
        &motor,
        &Purchase {
            ordered: 10,
            early: 0,
            dates: (20, 20, 21),
        },
    );
    add_closed_job(&mut s, &motor, 10, (20, 19));
    let result = plan(&s).unwrap();
    // MRP orders nothing. The purchase for the job now covers the sale and is late.
    assert!(
        result.planned_orders.is_empty(),
        "{:?}",
        result.planned_orders
    );
    assert_eq!(result.requirements.len(), 1);
    let peg = &result.peggings[0];
    assert_eq!(
        (peg.pegged_qty, peg.effective_avail_date),
        (Decimal::TEN, Some(day(20)))
    );
}

#[test]
fn a_late_lot_books_nothing_and_expects_the_first_free_hours() {
    // Three days of work for day 10 and two for day 2. Days 0 and 1 are taken.
    let (mut s, _) = pumps(&[(24, 10), (16, 2)]);
    let c = s.capacity.as_mut().unwrap();
    let booked = BTreeMap::from([(day(0), 8 * HOUR), (day(1), 8 * HOUR)]);
    let center = key("M");
    let operation = ReleasedOperation {
        work_center_id: &center,
        open_s: 16 * HOUR,
        booked: &booked,
    };
    c.add_released_order([operation], day(0)).unwrap();
    let result = plan(&s).unwrap();
    assert_eq!(new_lots(&s), [lot(16, 0, 4), lot(24, 7, 10)]);
    let late = result.planned_orders[0].id;
    assert!(
        result
            .planned_order_loads
            .iter()
            .all(|row| row.planned_order_id != late)
    );
    let delay = result
        .actions_by_type(ActionType::CapacityDelay)
        .next()
        .unwrap();
    assert_eq!(delay.suggested_date, Some(day(2)));
    assert_eq!(delay.reason, "Insufficient capacity at Mill.");
    // The lot is ready on day 4 and not on day 2.
    let compact = mrp_core::plan_compact(&s).unwrap();
    let [delay] = compact.capacity_delays() else {
        unreachable!("one late lot")
    };
    assert_eq!(
        (delay.planned_order_id, delay.days, &delay.work_center_id),
        (late, 2, &center)
    );
    // Three hours of a past day move only the finish of the late lot.
    s.capacity
        .as_mut()
        .unwrap()
        .past_open_s
        .insert(key("M"), 3 * HOUR);
    s.capacity.as_mut().unwrap().stored_operations.clear();
    assert_eq!(new_lots(&s), [lot(16, 0, 2), lot(24, 7, 10)]);
    s.demands[1].need_date = day(1);
    assert_eq!(new_lots(&s), [lot(16, 0, 3), lot(24, 7, 10)]);
}

#[test]
fn hours_of_a_finished_early_job_stay_and_a_late_job_has_none() {
    let (mut s, _) = pumps(&[(8, 10)]);
    let center = key("M");
    let mut book = |open_s, booked: &[(NaiveDate, i64)]| {
        let booked = booked.iter().copied().collect();
        let operation = ReleasedOperation {
            work_center_id: &center,
            open_s,
            booked: &booked,
        };
        let c = s.capacity.as_mut().unwrap();
        c.stored_operations.clear();
        c.past_open_s.clear();
        c.add_released_order([operation], day(0)).unwrap();
        new_lots(&s)
    };
    // Day 9 belongs to the other job, also after it is done.
    let taken = [(day(9), 8 * HOUR)];
    assert_eq!(book(8 * HOUR, &taken), [lot(8, 8, 9)]);
    assert_eq!(book(0, &taken), [lot(8, 8, 9)]);
    assert_eq!(book(8 * HOUR, &[]), [lot(8, 9, 10)]);
}

#[test]
fn the_latest_need_takes_its_hours_first() {
    // One item sold on two days, and another one between them.
    let mut b = SnapshotBuilder::default();
    let (a, z) = (b.item("a"), b.item("z"));
    for item in [&a, &z] {
        let bom = b.bom(item);
        b.make(item, &bom, 1);
    }
    b.sale(&a, 8, 5);
    b.sale(&a, 8, 11);
    b.sale(&z, 16, 11);
    let mut s = b.build();
    hours(&mut s);
    // Item a wins the tie on day 11. Its earlier lot comes after both.
    let rows = [lot(8, 4, 5), lot(8, 10, 11), lot(16, 8, 10)];
    assert_eq!(new_lots(&s), rows);
    // A new sale moves no lot with a later need date.
    let mut b = SnapshotBuilder::default();
    b.item("z");
    b.sale(&z, 8, 5);
    let mut sale = b.build().demands.remove(0);
    sale.demand = mrp_core::DemandRef::SalesOrderLine(key("new"));
    s.demands.push(sale);
    let rows = [lot(8, 4, 5), lot(8, 10, 11), lot(8, 3, 4), lot(16, 8, 10)];
    assert_eq!(new_lots(&s), rows);
}

#[test]
fn a_real_order_that_is_ten_days_late_or_lost_its_sale_stays() {
    for capacity in [false, true] {
        let (mut s, motor) = motors(&[(10, 5), (10, 30)], 0);
        if !capacity {
            s.capacity = None;
        }
        add(
            &mut s,
            &motor,
            &Purchase {
                ordered: 10,
                early: 0,
                dates: (5, 5, 6),
            },
        );
        s.snapshot_date = day(15);
        // The order counts for day 5. Only the sale of day 30 gets a lot.
        assert_eq!(new_lots(&s), [lot(10, 27, 30)]);
        // Without the sale of day 5, the order covers the next sale.
        s.demands.remove(0);
        assert!(new_lots(&s).is_empty());
        s.demands.clear();
        let result = plan(&s).unwrap();
        let types: Vec<_> = result.actions.iter().map(|a| a.action_type).collect();
        assert_eq!(
            types,
            [ActionType::ExcessWithinHorizon, ActionType::LateComponent]
        );
    }
}

#[test]
fn a_refill_leaves_a_receipt_that_is_on_time_to_its_need() {
    // The refill of today arrives on day 3. The purchase of day 1 serves the sale.
    let (mut s, motor) = motors(&[(5, 1)], 0);
    let mut b = SnapshotBuilder::default();
    b.item("motor");
    let purchase = b.po(&motor, 5, 1);
    s.supplies = b.build().supplies;
    s.policies[0].safety_stock_qty = 5.into();
    let result = plan(&s).unwrap();
    assert_eq!(new_lots(&s), [lot(5, 0, 3)]);
    let pegs: Vec<_> = result
        .peggings
        .iter()
        .map(|p| (&p.supply, p.late))
        .collect();
    assert_eq!(pegs, [(&purchase, false)]);
}

#[test]
fn a_period_that_is_too_long_stays_too_long_after_a_release() {
    let (mut s, pump) = pumps(&[(8, 3), (8, 3), (80, 9)]);
    s.policies[0].combine_days = 0;
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(10);
    let quantities = |s: &PlanningSnapshot| -> Vec<_> {
        let rows = plan(s).unwrap().planned_orders;
        rows.iter().map(|o| o.quantity).collect()
    };
    // All 96 units need twelve days, so each need gets its own lot.
    assert_eq!(quantities(&s), [8.into(), 8.into(), 80.into()]);
    // The lot for day 9 is late, so it becomes real on day 0. Alone, 16 units would fit.
    add(
        &mut s,
        &pump,
        &Purchase {
            ordered: 80,
            early: 0,
            dates: (9, 9, 10),
        },
    );
    assert_eq!(quantities(&s), [8.into(), 8.into()]);
}

#[test]
fn a_waiting_lot_keeps_its_number_after_its_neighbor_became_real() {
    // Two pumps for one sale. Pump 2 took its motor and is done, pump 1 still waits.
    let (mut s, pump) = pumps(&[(2, 16)]);
    s.policies[0].combine_days = 0;
    s.sources[0].max_order_qty = Some(Decimal::ONE);
    let numbers = |s: &PlanningSnapshot| -> Vec<_> {
        let result = plan_compact(s).unwrap();
        let ids: Vec<_> = result.planned_orders().map(|o| o.id).collect();
        ids.iter()
            .map(|id| result.lot_origin(*id).unwrap().number)
            .collect()
    };
    assert_eq!(numbers(&s), [1, 2]);
    add(
        &mut s,
        &pump,
        &Purchase {
            ordered: 0,
            early: 1,
            dates: (16, 16, 17),
        },
    );
    s.history.as_mut().unwrap().orders[0].origin.number = 2;
    assert_eq!(numbers(&s), [1]);
}

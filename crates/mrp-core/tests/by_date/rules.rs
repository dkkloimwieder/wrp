//! One small case for each rule of the plan by date.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use mrp_core::fixture::{SnapshotBuilder, day};
use mrp_core::{
    ActionType, CapacityDay, CapacityInput, CapacityOperation, OrderType, PlanningSnapshot,
    PoolNodeKey, ReleasedOperation, WorkCenterCapacity, plan, plan_compact,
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
    (s, motor)
}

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
    let lot = result.planned_orders().next().unwrap();
    assert_eq!(
        (lot.mrp_start_date, lot.mrp_due_date),
        (Some(day(9)), Some(day(10)))
    );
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
fn a_real_order_keeps_the_need_of_its_receipt_date() {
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
fn a_refill_precedes_the_purchase_by_material_date() {
    // The day zero refill precedes the day one purchase in assignment.
    let (mut s, motor) = motors(&[(5, 1)], 0);
    let mut b = SnapshotBuilder::default();
    b.item("motor");
    b.po(&motor, 5, 1);
    s.supplies = b.build().supplies;
    // Test a separate refill before the purchase.
    s.open_order_tolerance_days = Some(0);
    s.policies[0].safety_stock_qty = 5.into();
    let result = plan(&s).unwrap();
    assert_eq!(new_lots(&s), [lot(5, 0, 3)]);
    let pegs: Vec<_> = result
        .peggings
        .iter()
        .map(|p| (&p.supply, p.late))
        .collect();
    assert_eq!(
        pegs,
        [(
            &mrp_core::SupplyRef::Planned(result.planned_orders[0].id),
            true
        )]
    );
}

#[test]
fn an_open_late_lot_leaves_only_the_first_day_of_the_period() {
    let (mut s, pump) = pumps(&[(8, 3), (8, 3), (80, 9)]);
    s.policies[0].combine_days = 0;
    s.policies[0].lot_sizing_rule = mrp_core::LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(10);
    let mut b = SnapshotBuilder::default();
    b.work_order(&pump, 80, 0, 10, Some(10));
    s.supplies = b.build().supplies;
    s.supplies[0].mrp_dates = Some(mrp_core::MrpDates {
        start: day(0),
        due: day(9),
    });
    s.supplies[0].bom_id.clone_from(&s.sources[0].bom_id);
    let result = plan(&s).unwrap();
    assert_eq!(result.planned_orders.len(), 1);
    assert_eq!(result.planned_orders[0].quantity, Decimal::from(16));
}

#[test]
fn earlier_finishes_keep_material_dates_and_lots() {
    use super::plant::{Features, plant};
    for features in ["pslt", "psltvLbfy", "psltvLbfyw"] {
        let mut changes = 0;
        for seed in 0..6 {
            let mut s = super::with_orders(seed, plant(seed, Features(features)));
            for row in &mut s.supplies {
                let due = row.fixed_receipt_date.unwrap();
                row.mrp_dates = Some(mrp_core::MrpDates {
                    start: row.start_date.unwrap_or(due),
                    due,
                });
            }
            let before = plan(&s).unwrap();
            for row in &mut s.supplies {
                let due = row.fixed_receipt_date.unwrap();
                if due > day(0) && row.start_date.is_none_or(|start| start < due) {
                    row.available_date = due.pred_opt();
                    row.fixed_receipt_date = row.available_date;
                    changes += 1;
                }
            }
            let after = plan(&s).unwrap();
            let values = |r: &mrp_core::PlanningResult| {
                r.planned_orders
                    .iter()
                    .map(|o| {
                        (
                            o.node.clone(),
                            o.quantity,
                            o.item_source_id.clone(),
                            o.mrp_start_date,
                            o.mrp_due_date,
                        )
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(values(&before), values(&after), "{features} seed {seed}");
        }
        assert!(changes > 0);
    }
}
fn two_levels(transfer: bool) -> PlanningSnapshot {
    let mut b = SnapshotBuilder::default();
    let (pump, motor) = (b.item("pump"), b.item("motor"));
    let bom = b.bom(&pump);
    b.component(&bom, &motor, 1);
    b.make(&pump, &bom, 1);
    b.sale(&pump, 8, 20);
    let job = b.work_order(&pump, 8, 14, 15, Some(1));
    b.work_order_input(&job, &motor, 8, 14);
    let mut unrated = None;
    let part = if transfer {
        let origin = b.site(&mrp_core::ExtKey("daily".into()));
        let part = b.item_at("motor", &origin);
        b.transfer(&motor, &origin, 2);
        b.transfer_awaiting_dispatch("line", &motor, &origin, 8, 12, 14);
        part
    } else {
        // The operations of the motor have no rates, so only its lead time counts.
        let part = b.item("wire");
        let bom = b.bom(&motor);
        b.component(&bom, &part, 1);
        b.make(&motor, &bom, 2);
        let job = b.work_order(&motor, 8, 12, 14, Some(2));
        b.work_order_input(&job, &part, 8, 12);
        unrated = Some(bom);
        part
    };
    b.buy(&part, 1);
    b.po(&part, 8, 15);
    let mut s = b.build();
    hours(&mut s);
    if let Some(bom) = unrated {
        s.capacity.as_mut().unwrap().routes.remove(&bom);
        s.supplies[1].bom_id = s.sources[1].bom_id.clone();
    }
    s.supplies[0].bom_id = s.sources[0].bom_id.clone();
    s
}

#[test]
fn a_late_part_covers_the_second_level_through_a_transfer_or_job() {
    for transfer in [false, true] {
        for receipt in [15, 17, 18] {
            let mut s = two_levels(transfer);
            let po = s.supplies.last_mut().unwrap();
            po.fixed_receipt_date = Some(day(receipt));
            po.available_date = Some(day(receipt));
            let r = plan(&s).unwrap();
            assert!(r.planned_orders.is_empty());
            let dates = r
                .actions_by_type(ActionType::RescheduleIn)
                .map(|a| (a.scheduled_date, a.suggested_date))
                .collect::<Vec<_>>();
            assert!(
                dates.contains(&(Some(day(receipt)), Some(day(12)))),
                "{transfer} {dates:?}"
            );
        }
    }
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

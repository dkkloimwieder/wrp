//! Hours moved the need of an open order to a day before every open order of its part.
//!
//! Day 0 is a Monday and each day is open. Station M makes eight units on each day. A pump
//! needs one motor, and a motor takes one day to buy. One job makes eight pumps on day 4 and
//! needs its motors on this day. Its sale is on day 10, so day 9 is early enough.

use chrono::NaiveDate;
use mrp_core::fixture::{SnapshotBuilder, day};
use mrp_core::{
    ActionTarget, ActionType, ExpiringStock, ExtKey, OrderType, PlanningSnapshot, PoolNodeKey, plan,
};
use rust_decimal::Decimal;

use super::plant::key;
use super::rules::{hours, lot, new_lots};

/// Type, scheduled date, suggested date and quantity of a message.
type Message = (ActionType, Option<NaiveDate>, Option<NaiveDate>, Decimal);

struct Shop {
    s: PlanningSnapshot,
    motor: PoolNodeKey,
}

/// The job, its sale and an open purchase of motors with its units and its day.
fn shop(sale: i32, purchase: Option<(i32, i32)>) -> Shop {
    let mut b = SnapshotBuilder::default();
    let (pump, motor) = (b.item("pump"), b.item("motor"));
    let bom = b.bom(&pump);
    b.component(&bom, &motor, 1);
    b.make(&pump, &bom, 1);
    b.buy(&motor, 1);
    b.sale(&pump, 8, sale);
    let job = b.work_order(&pump, 8, 4, 5, Some(1));
    b.work_order_input(&job, &motor, 8, 4);
    if let Some((units, day)) = purchase {
        b.po(&motor, units, day);
    }
    let mut s = b.build();
    hours(&mut s);
    s.supplies[0].bom_id = s.sources[0].bom_id.clone();
    Shop { s, motor }
}

/// Plans the rows in two orders and returns the messages about the last open order.
fn messages(s: &PlanningSnapshot) -> Vec<Message> {
    let result = plan(s).unwrap();
    let mut other = s.clone();
    other.policies.reverse();
    other.sources.reverse();
    other.supplies.reverse();
    other.demands.reverse();
    assert_eq!(plan(&other).unwrap(), result);
    let last = &s.supplies.last().unwrap().id;
    let about = |target: &ActionTarget| {
        *target == ActionTarget::PurchaseOrderLine(last.clone())
            || *target == ActionTarget::FirmPlannedOrder(last.clone())
    };
    let rows = result.actions.iter().filter(|row| about(&row.target));
    rows.map(|row| {
        let quantity = row.scheduled_qty.unwrap_or_default();
        (
            row.action_type,
            row.scheduled_date,
            row.suggested_date,
            quantity,
        )
    })
    .collect()
}

fn expedite(from: i32, to: i32, units: i32) -> Message {
    let dates = (Some(day(from)), Some(day(to)));
    (ActionType::RescheduleIn, dates.0, dates.1, units.into())
}

fn cancel(on: i32) -> Message {
    let units = 8.into();
    (ActionType::Cancel, Some(day(on)), None, units)
}

/// The rule keeps the purchase, and one message asks for it earlier.
fn assert_kept(s: &PlanningSnapshot) {
    assert_eq!(new_lots(s), []);
    assert_eq!(messages(s), [expedite(9, 4, 8)]);
}

/// MRP plans new motors for day 4, as for a real earlier need.
fn assert_new_lot(s: &PlanningSnapshot, purchase: i32) {
    assert_eq!(new_lots(s), [lot(8, 3, 4)]);
    assert_eq!(messages(s), [cancel(purchase)]);
}

fn set_receipt(s: &mut PlanningSnapshot, on: i32) {
    let purchase = s.supplies.last_mut().unwrap();
    purchase.fixed_receipt_date = Some(day(on));
    purchase.available_date = Some(day(on));
}

/// Test 12 of the order of the owner.
#[test]
fn a_need_that_hours_moved_keeps_the_open_order() {
    let Shop { s, motor } = shop(10, Some((8, 9)));
    assert_kept(&s);
    let result = plan(&s).unwrap();
    // The job waits for the motors, and its own message has the day on which it can end.
    let late: Vec<_> = result.actions_by_type(ActionType::LateComponent).collect();
    assert_eq!(late.len(), 1);
    let job = s.supplies[0].id.clone();
    assert_eq!(late[0].target, ActionTarget::WorkOrder(job));
    assert_eq!(late[0].suggested_date, Some(day(10)));
    let rows = result.requirements.iter();
    let row = rows.clone().find(|row| row.node == motor).unwrap();
    assert_eq!((row.need_date, row.covered_late_qty), (day(4), 8.into()));
}

#[test]
fn a_real_earlier_sale_gives_a_new_lot() {
    let Shop { s, .. } = shop(5, Some((8, 9)));
    assert_new_lot(&s, 9);
}

#[test]
fn only_the_missing_units_give_a_new_lot() {
    let Shop { s, .. } = shop(10, Some((5, 9)));
    assert_eq!(new_lots(&s), [lot(3, 3, 4)]);
    assert_eq!(messages(&s), [expedite(9, 4, 5)]);
    let Shop { s, .. } = shop(10, None);
    assert_eq!(new_lots(&s), [lot(8, 3, 4)]);
}

#[test]
fn an_order_that_is_too_late_without_hours_gives_a_new_lot() {
    let Shop { s, .. } = shop(10, Some((8, 10)));
    assert_new_lot(&s, 10);
}

#[test]
fn a_need_that_has_its_units_keeps_them() {
    // The sale of the pumps moved to day 40. Another sale needs motors on day 20.
    let Shop { mut s, motor } = shop(40, Some((8, 4)));
    let mut b = SnapshotBuilder::default();
    b.item("motor");
    b.sale(&motor, 8, 20);
    let mut sale = b.build().demands.remove(0);
    sale.demand = mrp_core::DemandRef::SalesOrderLine(key("motors"));
    s.demands.push(sale);
    assert_eq!(new_lots(&s), [lot(8, 19, 20)]);
    assert_eq!(messages(&s), []);
}

#[test]
fn units_that_expire_before_the_need_do_not_cover_it() {
    let Shop { mut s, motor } = shop(10, Some((8, 9)));
    let mut b = SnapshotBuilder::default();
    b.item("motor");
    b.free_stock(&motor, 0);
    s.opening_stock = b.build().opening_stock;
    s.opening_stock[0].expiring.insert(
        key("old"),
        ExpiringStock {
            free_qty: 8.into(),
            last_usable_date: day(3),
        },
    );
    assert_kept(&s);
}

#[test]
fn a_supply_that_is_uncertain_covers_nothing() {
    let Shop { mut s, motor } = shop(10, Some((8, 9)));
    let mut b = SnapshotBuilder::default();
    b.item("motor");
    let undated = b.undated_po(&motor, 8);
    s.supplies.insert(1, b.build().supplies.remove(0));
    assert_kept(&s);
    let pegs = plan(&s).unwrap().peggings;
    assert!(pegs.iter().all(|peg| peg.supply != undated));
}

#[test]
fn without_capacity_no_need_moved() {
    let Shop { mut s, .. } = shop(10, Some((8, 9)));
    s.capacity = None;
    assert_new_lot(&s, 9);
}

#[test]
fn a_safety_stock_of_the_part_gets_its_refill() {
    let Shop { mut s, .. } = shop(10, Some((8, 9)));
    s.policies[1].safety_stock_qty = Decimal::TWO;
    assert_eq!(new_lots(&s), [lot(2, 0, 1)]);
    assert_eq!(messages(&s), [expedite(9, 4, 8)]);
}

#[test]
fn the_next_plans_keep_the_order_too() {
    // On day 6, the day of the need is over.
    for today in [1, 3, 5, 6] {
        let Shop { mut s, .. } = shop(10, Some((8, 9)));
        s.snapshot_date = day(today);
        assert_eq!(new_lots(&s), [], "day {today}");
        let expected = expedite(9, today.max(4), 8);
        assert_eq!(messages(&s), [expected], "day {today}");
    }
}

#[test]
fn a_firm_planned_job_keeps_the_open_order() {
    let mut b = SnapshotBuilder::default();
    let (pump, motor) = (b.item("pump"), b.item("motor"));
    let bom = b.bom(&pump);
    b.component(&bom, &motor, 1);
    b.make(&pump, &bom, 1);
    let old_source = b.make(&pump, &bom, 1);
    b.buy(&motor, 1);
    b.sale(&pump, 8, 10);
    let job = b.firm_planned_order(&pump, 8, 5, OrderType::Work);
    b.firm_planned_order_line(&job, &motor, 8, 4);
    b.po(&motor, 8, 9);
    let mut s = b.build();
    hours(&mut s);
    s.sources[1].active = false;
    s.supplies[0].start_date = Some(day(4));
    s.supplies[0].item_source_id = Some(s.sources[0].id.clone());
    assert_kept(&s);
    // The order has a source that nobody uses any more, so MRP does not know its plan.
    s.supplies[0].item_source_id = Some(old_source);
    assert_new_lot(&s, 9);
}

#[test]
fn a_firm_purchase_that_the_rule_keeps_gets_the_message() {
    let Shop { mut s, motor } = shop(10, None);
    let mut b = SnapshotBuilder::default();
    b.item("motor");
    b.firm_planned_order(&motor, 8, 9, OrderType::Purchase);
    s.supplies.extend(b.build().supplies);
    assert_kept(&s);
    // A firm order that is late for another reason is frozen and has no message. Here a
    // sale of motors waits for it, because a new purchase also comes on day 9.
    s.supplies.remove(0);
    let mut b = SnapshotBuilder::default();
    b.item("motor");
    b.sale(&motor, 8, 8);
    s.demands = b.build().demands;
    s.snapshot_date = day(8);
    assert_eq!(new_lots(&s), []);
    assert_eq!(messages(&s), []);
}

/// Pumps whose motors have a second level below them.
///
/// The job runs on day 14 for the sale of day 20. The order of the motors ends on day 14 and
/// needs its units on day 12. The purchase of these units comes on day 15.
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
        let origin = b.site(&ExtKey("daily".into()));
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
fn hours_of_a_job_reach_the_parts_of_the_order_below_it() {
    for transfer in [true, false] {
        let mut s = two_levels(transfer);
        assert_eq!(new_lots(&s), [], "transfer {transfer}");
        assert_eq!(messages(&s), [expedite(15, 12, 8)], "transfer {transfer}");
        // The latest dispatch and the latest start are on day 17.
        for (receipt, lots) in [(17, 0), (18, 1)] {
            set_receipt(&mut s, receipt);
            assert_eq!(new_lots(&s).len(), lots, "transfer {transfer}, {receipt}");
        }
    }
}

#[test]
fn a_need_with_a_reservation_takes_no_open_order() {
    let Shop { mut s, motor } = shop(10, Some((8, 9)));
    let mut b = SnapshotBuilder::default();
    b.item("motor");
    let stock = b.hard_inventory(&motor, 8);
    b.hard_allocation(&stock, &s.demands[1].demand, 8);
    let extra = b.build();
    s.opening_stock = extra.opening_stock;
    s.hard_allocations = extra.hard_allocations;
    assert_eq!(new_lots(&s), []);
    assert_eq!(messages(&s), [cancel(9)]);
}

#[test]
fn an_order_with_received_units_uses_the_hours_of_all_its_units() {
    // Eight of sixteen units are done. Both days of work end on day 10 at the latest.
    let Shop { mut s, .. } = shop(10, Some((8, 8)));
    s.supplies[0].received_qty = 8.into();
    assert_eq!(new_lots(&s), []);
    assert_eq!(messages(&s), [expedite(8, 4, 8)]);
    set_receipt(&mut s, 9);
    assert_new_lot(&s, 9);
}

#[test]
fn a_job_that_covers_no_need_has_no_plan_day() {
    // MRP made the job for the safety stock, or its sale is gone. No date tells when its
    // motors are early enough, so the start of the job counts.
    let Shop { mut s, .. } = shop(10, Some((8, 9)));
    s.demands.remove(0);
    assert_new_lot(&s, 9);
}

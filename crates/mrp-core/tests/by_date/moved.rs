//! Hours moved the need of an open order to a day before every open order of its part.
//!
//! Day 0 is a Monday and each day is open. Station M makes eight units on each day. A pump
//! needs one motor, and a motor takes one day to buy. One job makes eight pumps on day 4 and
//! needs its motors on this day. Its sale is on day 10, so day 9 is early enough.

use std::collections::BTreeMap;

use chrono::{Days, NaiveDate};
use mrp_core::fixture::{SnapshotBuilder, day};
use mrp_core::{
    ActionTarget, ActionType, EnabledSupply, ExpiringStock, ExtKey, LotSizingRule, OrderType,
    PlanningMethod, PlanningResult, PlanningSnapshot, PoolNodeKey, Requirement, SupplyRef,
    SupplyType, plan,
};
use rust_decimal::Decimal;

use super::plant::{Random, key};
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

/// Units and days of the rows of one plant. Its items are as in the other tests.
#[derive(Debug, Clone, Default)]
struct Rows {
    /// Jobs by their start day. Eight units take one day.
    jobs: Vec<(i32, i32)>,
    pump_sales: Vec<(i32, i32)>,
    motor_sales: Vec<(i32, i32)>,
    purchases: Vec<(i32, i32)>,
    /// Units of pumps and motors in stock, and their safety stocks.
    stock: (i32, i32),
    safety_stock: (i32, i32),
    lead_days: u32,
}

const fn end_of_job(units: i32, start: i32) -> i32 {
    start + (units + 7) / 8
}

impl Rows {
    /// One job of eight pumps on day 4 and its sale on day 10.
    fn one_job() -> Self {
        Self {
            jobs: vec![(8, 4)],
            pump_sales: vec![(8, 10)],
            lead_days: 1,
            ..Self::default()
        }
    }

    fn build(&self) -> PlanningSnapshot {
        let mut b = SnapshotBuilder::default();
        let (pump, motor) = (b.item("pump"), b.item("motor"));
        let bom = b.bom(&pump);
        b.component(&bom, &motor, 1);
        b.make(&pump, &bom, 1);
        b.buy(&motor, self.lead_days);
        for &(units, day) in &self.pump_sales {
            b.sale(&pump, units, day);
        }
        for &(units, day) in &self.motor_sales {
            b.sale(&motor, units, day);
        }
        for &(units, start) in &self.jobs {
            let end = end_of_job(units, start);
            let days = u32::try_from(end - start).unwrap();
            let job = b.work_order(&pump, units, start, end, Some(days));
            b.work_order_input(&job, &motor, units, start);
        }
        for &(units, day) in &self.purchases {
            b.po(&motor, units, day);
        }
        b.free_stock(&pump, self.stock.0);
        b.free_stock(&motor, self.stock.1);
        let mut s = b.build();
        hours(&mut s);
        let bom = s.sources[0].bom_id.clone();
        for job in &mut s.supplies[..self.jobs.len()] {
            job.bom_id.clone_from(&bom);
        }
        s.policies[0].safety_stock_qty = self.safety_stock.0.into();
        s.policies[1].safety_stock_qty = self.safety_stock.1.into();
        s
    }
}

/// Lots of the motors with their units, release and receipt.
fn motor_lots(result: &PlanningResult) -> Vec<(Decimal, NaiveDate, NaiveDate)> {
    let lots = result.planned_orders.iter();
    let lots = lots.filter(|lot| lot.node.item_id == key("motor"));
    let mut lots: Vec<_> = lots
        .map(|lot| (lot.quantity, lot.release_date, lot.receipt_date))
        .collect();
    lots.sort_unstable_by_key(|lot| (lot.2, lot.1, lot.0));
    lots
}

/// Checks the new lots of motors and all messages about purchases, by day of the purchase.
fn assert_advice(
    s: &PlanningSnapshot,
    lots: &[(Decimal, NaiveDate, NaiveDate)],
    expected: &[(i32, ActionType, Option<i32>)],
) {
    let result = plan(s).unwrap();
    assert_eq!(motor_lots(&result), lots);
    let messages = result.actions.iter();
    let messages = messages.filter(|m| matches!(m.target, ActionTarget::PurchaseOrderLine(_)));
    let messages: Vec<_> = messages
        .map(|m| (m.scheduled_date, m.action_type, m.suggested_date))
        .collect();
    let expected = expected.iter();
    let expected: Vec<_> = expected
        .map(|&(from, action, to)| (Some(day(from)), action, to.map(day)))
        .collect();
    assert_eq!(messages, expected);
}

const EXPEDITE: ActionType = ActionType::RescheduleIn;

#[test]
fn an_order_that_comes_in_time_stays_with_its_job() {
    // A sale of day 2 has no units. Its new lot comes before the purchase.
    let mut rows = Rows {
        motor_sales: vec![(8, 2), (8, 6)],
        purchases: vec![(8, 4)],
        ..Rows::one_job()
    };
    assert_advice(&rows.build(), &[lot(8, 1, 2), lot(8, 5, 6)], &[]);
    // The sale is overdue, and its new lot comes on day 3.
    rows.motor_sales[0] = (2, -1);
    rows.lead_days = 3;
    assert_advice(&rows.build(), &[lot(2, 0, 3), lot(8, 3, 6)], &[]);
}

#[test]
fn units_that_are_there_stay_with_the_job() {
    // Five units come on time and three come later. Another sale needs five units.
    let mut rows = Rows {
        motor_sales: vec![(5, 6)],
        purchases: vec![(5, 4), (3, 9)],
        ..Rows::one_job()
    };
    let message = [(9, EXPEDITE, Some(4))];
    assert_advice(&rows.build(), &[lot(5, 5, 6)], &message);
    // The five units are in stock, and a new lot takes six days.
    rows.motor_sales = vec![(5, 7)];
    rows.purchases.remove(0);
    rows.stock.1 = 5;
    rows.lead_days = 6;
    assert_advice(&rows.build(), &[lot(5, 1, 7)], &message);
}

/// The stock of pumps needs the job on day 6, although a sale of day 40 takes its units.
fn distant_sale() -> Rows {
    Rows {
        pump_sales: vec![(8, 6), (8, 40)],
        purchases: vec![(8, 38)],
        stock: (8, 0),
        safety_stock: (8, 0),
        ..Rows::one_job()
    }
}

#[test]
fn a_real_shortage_of_the_safety_stock_does_not_wait_for_a_distant_order() {
    let mut s = distant_sale().build();
    let message = [(38, ActionType::RescheduleOut, Some(39))];
    assert_advice(&s, &[lot(8, 3, 4)], &message);
    // A sale of day 5 takes the pumps, and the purchase comes on day 30.
    s.demands[0].need_date = day(5);
    set_receipt(&mut s, 30);
    let result = plan(&s).unwrap();
    assert_eq!(motor_lots(&result)[0], lot(8, 3, 4));
    assert_eq!(result.actions_by_type(EXPEDITE).count(), 0);
}

#[test]
fn a_real_reorder_does_not_wait_for_a_distant_order() {
    for point in [2, 8] {
        let mut s = distant_sale().build();
        let policy = &mut s.policies[0];
        policy.safety_stock_qty = Decimal::ZERO;
        policy.planning_method = PlanningMethod::Rop;
        policy.lot_sizing_rule = LotSizingRule::Foq;
        policy.reorder_point_qty = Some(point.into());
        policy.fixed_order_qty = Some(8.into());
        let result = plan(&s).unwrap();
        assert_eq!(motor_lots(&result)[0], lot(8, 3, 4), "{point}");
        assert_eq!(result.actions_by_type(EXPEDITE).count(), 0, "{point}");
    }
}

#[test]
fn a_refill_that_hours_moved_keeps_the_open_order() {
    // The pumps fall below the safety stock on day 10. No sale takes the units of the job.
    let mut rows = Rows {
        purchases: vec![(8, 9)],
        stock: (8, 0),
        safety_stock: (8, 0),
        ..Rows::one_job()
    };
    let message = [(9, EXPEDITE, Some(4))];
    assert_advice(&rows.build(), &[], &message);
    // A distant sale needs new pumps, and they get their own motors.
    rows.pump_sales.push((8, 40));
    assert_advice(&rows.build(), &[lot(8, 38, 39)], &message);
}

/// Adds a second vendor of motors with a lower priority.
fn add_vendor(s: &mut PlanningSnapshot, lead_days: u32) {
    let mut second = s.sources[1].clone();
    second.id = key("second vendor");
    second.priority = 2;
    second.lead_time_days = lead_days;
    s.sources.push(second);
}

#[test]
fn units_without_an_open_order_keep_the_source_of_their_real_day() {
    // The first vendor needs eight days and the second one three.
    let mut rows = Rows {
        lead_days: 8,
        ..Rows::one_job()
    };
    for purchases in [vec![], vec![(3, 9)]] {
        let units = 8 - purchases.iter().map(|row: &(i32, i32)| row.0).sum::<i32>();
        rows.purchases = purchases;
        let mut s = rows.build();
        add_vendor(&mut s, 3);
        let result = plan(&s).unwrap();
        assert_eq!(motor_lots(&result), [lot(units, 1, 4)]);
        assert_eq!(
            result.planned_orders[0].item_source_id,
            key("second vendor")
        );
    }
}

#[test]
fn units_without_an_open_order_join_no_later_lot() {
    // The sale of day 40 needs the job and one more lot of pumps.
    let rows = Rows {
        pump_sales: vec![(16, 40)],
        ..Rows::one_job()
    };
    assert_advice(&rows.build(), &[lot(8, 3, 4), lot(8, 38, 39)], &[]);
}

#[test]
fn a_safety_stock_that_covers_the_job_gives_no_second_order() {
    // The job takes the safety stock on day 4, and the purchase fills it again on day 9.
    let rows = Rows {
        purchases: vec![(8, 9)],
        stock: (0, 8),
        safety_stock: (0, 8),
        ..Rows::one_job()
    };
    assert_advice(&rows.build(), &[], &[]);
    // A real earlier need of the same units gets its refill.
    let real = Rows {
        pump_sales: vec![(8, 5)],
        ..rows
    };
    let lots = motor_lots(&plan(&real.build()).unwrap());
    assert_eq!(lots, [lot(8, 3, 4)]);
}

#[test]
fn of_two_jobs_the_first_one_keeps_the_open_order() {
    for order in [[(8, 4), (8, 8)], [(8, 8), (8, 4)]] {
        let rows = Rows {
            jobs: order.to_vec(),
            pump_sales: vec![(16, 10)],
            purchases: vec![(8, 9)],
            ..Rows::one_job()
        };
        assert_advice(&rows.build(), &[lot(8, 7, 8)], &[(9, EXPEDITE, Some(4))]);
    }
}

#[test]
fn a_job_takes_the_first_order_that_nobody_else_needs() {
    let mut rows = Rows {
        motor_sales: vec![(8, 8)],
        purchases: vec![(8, 7), (8, 8)],
        ..Rows::one_job()
    };
    assert_advice(&rows.build(), &[], &[(7, EXPEDITE, Some(4))]);
    // The sale needs the first order, so the job takes the second one.
    rows.motor_sales = vec![(8, 7)];
    assert_advice(&rows.build(), &[], &[(8, EXPEDITE, Some(4))]);
}

#[test]
fn new_pumps_for_a_later_sale_get_the_new_lot() {
    // MRP must plan eight motors. The order belongs to the job, and the pumps for the sale of
    // day 11 can wait for new motors, because they still come in time.
    let rows = Rows {
        pump_sales: vec![(8, 10), (8, 11)],
        purchases: vec![(8, 9)],
        ..Rows::one_job()
    };
    assert_advice(&rows.build(), &[lot(8, 9, 10)], &[(9, EXPEDITE, Some(4))]);
}

/// The normal case of the order of the owner: a later need uses the part too.
#[test]
fn the_job_keeps_its_order_and_a_later_sale_gets_the_new_lot() {
    let mut rows = Rows {
        motor_sales: vec![(8, 20)],
        purchases: vec![(8, 9)],
        lead_days: 6,
        ..Rows::one_job()
    };
    let s = rows.build();
    assert_advice(&s, &[lot(8, 14, 20)], &[(9, EXPEDITE, Some(4))]);
    let result = plan(&s).unwrap();
    let sales = result.requirements.iter();
    let sales = sales.filter(|row| row.enables_supply.is_none());
    for sale in sales {
        assert!(served_on_time(sale), "{sale:?}");
    }
    // A new lot takes twelve days, so it is too late for a sale of day 11. The job also gets
    // the purchase sooner than a new lot, and the sale waits as without the rule.
    rows.motor_sales = vec![(8, 11)];
    rows.lead_days = 12;
    let s = rows.build();
    assert_eq!(plan(&s).unwrap(), plan(&without_plan_days(&s)).unwrap());
}

#[test]
fn a_job_that_loses_its_order_keeps_the_next_one() {
    // The first job takes the purchase of day 9 from the sale of day 12. The sale then takes
    // the purchase of day 12 from the second job, and this job keeps the one of day 20.
    let rows = Rows {
        jobs: vec![(8, 4), (8, 13)],
        pump_sales: vec![(8, 10), (8, 40)],
        motor_sales: vec![(8, 12)],
        purchases: vec![(8, 9), (8, 12), (8, 20)],
        ..Rows::one_job()
    };
    let messages = [(9, EXPEDITE, Some(4)), (20, EXPEDITE, Some(13))];
    assert_advice(&rows.build(), &[], &messages);
}

#[test]
fn a_small_change_inside_the_dampener_gives_no_message() {
    let mut s = shop(10, Some((8, 9))).s;
    s.policies[1].reschedule_in_dampener_days = 5;
    assert_eq!(new_lots(&s), []);
    assert_eq!(messages(&s), []);
}

#[test]
fn a_job_uses_a_safety_stock_that_expires() {
    // Nobody can use the motors in stock after day 6. If they stay for the safety stock, MRP
    // loses them and orders eight more.
    let mut s = Rows {
        motor_sales: vec![(8, 20)],
        purchases: vec![(8, 9)],
        stock: (0, 8),
        safety_stock: (0, 8),
        ..Rows::one_job()
    }
    .build();
    let motors = &mut s.opening_stock[1];
    let old = ExpiringStock {
        free_qty: std::mem::take(&mut motors.free_qty),
        last_usable_date: day(6),
    };
    motors.expiring.insert(key("old"), old);
    let lots = motor_lots(&plan(&s).unwrap());
    assert_eq!(lots.iter().map(|lot| lot.0).sum::<Decimal>(), 8.into());
}

#[test]
fn a_part_of_the_safety_stock_gives_no_second_order() {
    // The job takes two or seven units of the safety stock and the rest from the purchase.
    for units in [2, 7] {
        let rows = Rows {
            purchases: vec![(8, 9)],
            stock: (0, units),
            safety_stock: (0, units),
            ..Rows::one_job()
        };
        assert_advice(&rows.build(), &[], &[(9, EXPEDITE, Some(4))]);
    }
}

#[test]
fn a_delayed_order_counts_from_its_first_date() {
    // The purchase was for day 6, but the vendor promised day 20.
    let mut s = shop(10, Some((8, 20))).s;
    s.supplies[1].wanted_date = Some(day(6));
    assert_eq!(new_lots(&s), []);
    assert_eq!(messages(&s), [expedite(20, 4, 8)]);
}

#[test]
fn a_later_sale_day_counts_like_hours() {
    // The snapshot does not say why the job starts so early.
    let rows = Rows {
        pump_sales: vec![(8, 40)],
        purchases: vec![(8, 30)],
        ..Rows::one_job()
    };
    assert_advice(&rows.build(), &[], &[(30, EXPEDITE, Some(4))]);
}

#[test]
fn an_open_job_counts_from_its_planned_day() {
    // The frames of day 9 are free, but their motors come on day 21. The pumps wait for them,
    // as new pumps in place of the job do too.
    let mut s = Levels {
        pump_jobs: vec![(8, 4)],
        frame_jobs: vec![(8, 8)],
        pump_sales: vec![(8, 10)],
        lead_days: 20,
        open_motors: true,
        ..Levels::default()
    }
    .build();
    let frames = |s: &PlanningSnapshot| {
        let result = plan(s).unwrap();
        assert_eq!(lots_of(&result, "frame"), []);
        let sale = result
            .requirements
            .into_iter()
            .find(|row| row.enables_supply.is_none());
        sale.unwrap().projected_coverage_date
    };
    let own = frames(&s);
    s.supplies.remove(0);
    s.demands.retain(|row| row.node.item_id != key("frame"));
    assert_eq!(own, frames(&s));
}

#[test]
fn a_made_part_stays_with_a_later_sale() {
    // MRP does not know when the motors for new frames come, so the sale keeps the frames.
    let s = Levels {
        pump_jobs: vec![(8, 4)],
        frame_jobs: vec![(8, 8)],
        pump_sales: vec![(8, 10)],
        frame_sales: vec![(8, 20)],
        lead_days: 1,
        ..Levels::default()
    }
    .build();
    let result = plan(&s).unwrap();
    assert_eq!(lots_of(&result, "frame"), [(8.into(), day(4))]);
}

#[test]
fn a_transfer_on_its_way_covers_the_job_without_a_message() {
    let Shop { mut s, motor } = shop(10, None);
    let mut b = SnapshotBuilder::default();
    b.item("motor");
    let origin = b.site(&key("daily"));
    b.transfer_in_transit("line", &motor, &origin, 8, 9);
    let extra = b.build();
    s.sites = extra.sites;
    s.supplies.extend(extra.supplies);
    let result = plan(&s).unwrap();
    assert_eq!(motor_lots(&result), []);
    let types: Vec<_> = result.actions.iter().map(|m| m.action_type).collect();
    assert_eq!(types, [ActionType::LateComponent]);
}

#[test]
fn a_job_takes_no_order_from_another_job() {
    // The first job needs an order by day 5. The second one has this order in time, and its
    // sale is on day 23.
    let rows = Rows {
        jobs: vec![(8, 3), (8, 11)],
        pump_sales: vec![(8, 6), (8, 23)],
        purchases: vec![(8, 5)],
        ..Rows::one_job()
    };
    let message = [(5, ActionType::RescheduleOut, Some(11))];
    assert_advice(&rows.build(), &[lot(8, 2, 3)], &message);
}

#[test]
fn stock_that_expires_does_not_cover_the_safety_stock() {
    // The pumps in stock are the safety stock, but nobody can use them after day 4. So the
    // stock needs the job on day 5, and the purchase of day 38 is too late for it.
    let mut s = Rows {
        pump_sales: vec![(8, 40)],
        purchases: vec![(8, 38)],
        safety_stock: (8, 0),
        ..Rows::one_job()
    }
    .build();
    let stock = &mut s.opening_stock[0];
    assert_eq!(stock.node.item_id, key("pump"));
    let lot_of_pumps = ExpiringStock {
        free_qty: 8.into(),
        last_usable_date: day(4),
    };
    stock.expiring.insert(key("old"), lot_of_pumps);
    let result = plan(&s).unwrap();
    assert!(motor_lots(&result).contains(&lot(8, 3, 4)));
    assert_eq!(result.actions_by_type(EXPEDITE).count(), 0);
}

#[test]
fn a_firm_purchase_that_replaces_the_kept_order_gets_the_message() {
    // The sale of motors uses the safety stock, so the firm purchase of day 7 is free. It
    // comes before the purchase of day 9 and serves the job.
    let mut s = Rows {
        motor_sales: vec![(8, 8)],
        purchases: vec![(8, 9)],
        stock: (0, 8),
        safety_stock: (0, 8),
        ..Rows::one_job()
    }
    .build();
    let motor = s.supplies[1].node.clone();
    let mut b = SnapshotBuilder::default();
    b.item("motor");
    b.firm_planned_order(&motor, 8, 7, OrderType::Purchase);
    s.supplies.extend(b.build().supplies);
    assert_eq!(motor_lots(&plan(&s).unwrap()), []);
    assert_eq!(messages(&s), [expedite(7, 4, 8)]);
}

/// Pumps from frames, and frames from motors. Frames also have sales.
#[derive(Debug, Clone, Default)]
struct Levels {
    /// Jobs by their start day, as in [Rows].
    pump_jobs: Vec<(i32, i32)>,
    frame_jobs: Vec<(i32, i32)>,
    pump_sales: Vec<(i32, i32)>,
    frame_sales: Vec<(i32, i32)>,
    purchases: Vec<(i32, i32)>,
    lead_days: u32,
    /// Whether the frame jobs still need their motors.
    open_motors: bool,
}

impl Levels {
    fn build(&self) -> PlanningSnapshot {
        let mut b = SnapshotBuilder::default();
        let (pump, frame, motor) = (b.item("pump"), b.item("frame"), b.item("motor"));
        for (item, part) in [(&pump, &frame), (&frame, &motor)] {
            let bom = b.bom(item);
            b.component(&bom, part, 1);
            b.make(item, &bom, 1);
        }
        b.buy(&motor, self.lead_days);
        for (node, sales) in [(&pump, &self.pump_sales), (&frame, &self.frame_sales)] {
            for &(units, day) in sales {
                b.sale(node, units, day);
            }
        }
        for (node, jobs) in [(&pump, &self.pump_jobs), (&frame, &self.frame_jobs)] {
            for &(units, start) in jobs {
                let end = end_of_job(units, start);
                let days = u32::try_from(end - start).unwrap();
                let job = b.work_order(node, units, start, end, Some(days));
                if node == &pump {
                    b.work_order_input(&job, &frame, units, start);
                } else if self.open_motors {
                    b.work_order_input(&job, &motor, units, start);
                }
            }
        }
        for &(units, day) in &self.purchases {
            b.po(&motor, units, day);
        }
        let mut s = b.build();
        hours(&mut s);
        let boms = [0, 1].map(|i| s.sources[i].bom_id.clone());
        for job in &mut s.supplies {
            let i = usize::from(job.node == frame);
            if job.supply_type == SupplyType::WorkOrder {
                job.bom_id.clone_from(&boms[i]);
            }
        }
        s
    }
}

/// Units and receipt of the new lots of an item.
fn lots_of(result: &PlanningResult, item: &str) -> Vec<(Decimal, NaiveDate)> {
    let lots = result.planned_orders.iter();
    let lots = lots.filter(|lot| lot.node.item_id == key(item));
    lots.map(|lot| (lot.quantity, lot.projected_available_date.unwrap()))
        .collect()
}

#[test]
fn a_job_takes_no_made_part_from_a_sale() {
    // The frames of the job of day 8 are for the sale of day 10. New frames come on day 21,
    // because their motors take 20 days. The pumps are for a sale of day 40.
    let s = Levels {
        pump_jobs: vec![(8, 4)],
        frame_jobs: vec![(8, 8)],
        pump_sales: vec![(8, 40)],
        frame_sales: vec![(8, 10)],
        lead_days: 20,
        ..Levels::default()
    }
    .build();
    let result = plan(&s).unwrap();
    let sale = result
        .requirements
        .iter()
        .find(|row| row.enables_supply.is_none() && row.node.item_id == key("frame"));
    assert!(served_on_time(sale.unwrap()), "{sale:?}");
}

#[test]
fn a_job_keeps_all_its_open_orders() {
    // New frames for the 17 units come after three days, so the job waits for the sixteen
    // units of day 3. The last unit comes on day 7.
    for (last, combine_days) in [(1, 1), (4, 1), (1, 7), (1, 0)] {
        let mut s = Levels {
            pump_jobs: vec![(17, 1)],
            frame_jobs: vec![(16, 1), (last, 6)],
            pump_sales: vec![(17, 30)],
            lead_days: 1,
            ..Levels::default()
        }
        .build();
        s.policies[1].combine_days = combine_days;
        let result = plan(&s).unwrap();
        assert_eq!(lots_of(&result, "frame"), [], "{last} {combine_days}");
        let messages = result
            .actions
            .iter()
            .filter(|m| matches!(m.target, ActionTarget::WorkOrder(_)));
        let types: Vec<_> = messages.map(|m| m.action_type).collect();
        assert_eq!(
            types.iter().filter(|x| **x == EXPEDITE).count(),
            2,
            "{types:?}"
        );
    }
}

/// The same plant if MRP does not know the plan of its open orders.
fn without_plan_days(s: &PlanningSnapshot) -> PlanningSnapshot {
    let mut s = s.clone();
    for order in &mut s.supplies {
        order.bom_id = None;
    }
    s
}

fn served_on_time(row: &Requirement) -> bool {
    row.covered_on_time_qty == row.required_qty
}

fn is_later(row: &Requirement, other: &Requirement) -> bool {
    match (row.projected_coverage_date, other.projected_coverage_date) {
        (Some(a), Some(b)) => a > b,
        (a, b) => a.is_none() && b.is_some(),
    }
}

/// Day on which the stock of pumps falls below the safety stock without a job.
fn day_of_shortage(rows: &Rows, job: usize) -> Option<NaiveDate> {
    let units = |list: &[(i32, i32)], last: i32| -> i32 {
        let list = list.iter().filter(|(_, day)| *day <= last);
        list.map(|(units, _)| units).sum()
    };
    let others = rows.jobs.iter().enumerate().filter(|(i, _)| *i != job);
    let others: Vec<_> = others
        .map(|(_, &(units, start))| (units, end_of_job(units, start)))
        .collect();
    let left = |last| rows.stock.0 + units(&others, last) - units(&rows.pump_sales, last);
    // An earlier shortage waits for an earlier order.
    let end = end_of_job(rows.jobs[job].0, rows.jobs[job].1);
    let first = (end..60).find(|&last| left(last) < rows.safety_stock.0);
    first.filter(|_| rows.safety_stock.0 > 0).map(day)
}

/// Day on which a job must have its motors, or none if nobody needs the job.
fn last_start(result: &PlanningResult, rows: &Rows, id: &ExtKey, job: usize) -> Option<NaiveDate> {
    let supply = SupplyRef::External {
        supply_type: SupplyType::WorkOrder,
        id: id.clone(),
    };
    let pegs = result.peggings.iter().filter(|peg| peg.supply == supply);
    let needs: Vec<_> = pegs.map(|peg| peg.requirement_id).collect();
    let needs = result.requirements.iter().filter(|r| needs.contains(&r.id));
    let needs = needs.map(|row| row.need_date);
    let need = needs.chain(day_of_shortage(rows, job)).min()?;
    let days = end_of_job(rows.jobs[job].0, 0);
    Some(need - Days::new(u64::try_from(days).unwrap()))
}

/// Whether a purchase between these days has free units.
fn free_purchase(
    s: &PlanningSnapshot,
    result: &PlanningResult,
    days: (NaiveDate, NaiveDate),
) -> bool {
    let purchases = s.supplies.iter();
    let mut purchases = purchases.filter(|row| row.supply_type != SupplyType::WorkOrder);
    purchases.any(|row| {
        let supply = SupplyRef::External {
            supply_type: row.supply_type,
            id: row.id.clone(),
        };
        let pegs = result.peggings.iter().filter(|peg| peg.supply == supply);
        let used: Decimal = pegs.map(|peg| peg.pegged_qty).sum();
        let on = row.available_date.unwrap();
        used < row.remaining_qty && days.0 < on && on <= days.1
    })
}

/// Checks that each unit counts once and that each message belongs to its order.
fn assert_books(s: &PlanningSnapshot, result: &PlanningResult) {
    let mut covered = BTreeMap::<_, Decimal>::new();
    let mut used = BTreeMap::<_, Decimal>::new();
    for peg in &result.peggings {
        *covered.entry(peg.requirement_id).or_default() += peg.pegged_qty;
        *used.entry(&peg.supply).or_default() += peg.pegged_qty;
    }
    let needs: BTreeMap<_, _> = result.requirements.iter().map(|r| (r.id, r)).collect();
    for row in &result.requirements {
        assert_eq!(covered.get(&row.id), Some(&row.required_qty), "{row:?}");
    }
    let stock = |node: &PoolNodeKey, lot: Option<&ExtKey>| -> Decimal {
        let rows = s.opening_stock.iter().filter(|row| row.node == *node);
        rows.map(|row| match lot {
            Some(lot) => row.expiring[lot].free_qty,
            None => row.free_qty,
        })
        .sum()
    };
    let mut messages = BTreeMap::<_, Vec<_>>::new();
    for message in &result.actions {
        let id = match &message.target {
            ActionTarget::PurchaseOrderLine(id)
            | ActionTarget::FirmPlannedOrder(id)
            | ActionTarget::WorkOrder(id) => id,
            _ => continue,
        };
        messages.entry(id).or_default().push(message);
    }
    for (supply, units) in used {
        let limit = match supply {
            SupplyRef::Planned(id) => {
                let lots = result.planned_orders.iter();
                lots.filter(|lot| lot.id == *id)
                    .map(|lot| lot.quantity)
                    .sum()
            }
            SupplyRef::External { id, .. } => {
                let orders = s.supplies.iter().filter(|order| order.id == *id);
                orders.map(|order| order.remaining_qty).sum()
            }
            SupplyRef::AggregatedInventory(node) => stock(node, None),
            SupplyRef::LotInventory { node, lot_id } => stock(node, Some(lot_id)),
            SupplyRef::HardInventory { .. } => unreachable!("no plant has a reservation"),
        };
        assert!(units <= limit, "{supply:?}: {units} of {limit}");
    }
    for order in &s.supplies {
        let messages = messages.remove(&order.id).unwrap_or_default();
        let supply = SupplyRef::External {
            supply_type: order.supply_type,
            id: order.id.clone(),
        };
        let pegs = result.peggings.iter().filter(|peg| peg.supply == supply);
        let first = pegs.map(|peg| needs[&peg.requirement_id].need_date).min();
        let expedite = messages.iter().filter(|m| m.action_type == EXPEDITE);
        let expedite: Vec<_> = expedite.collect();
        assert!(expedite.len() < 2, "{messages:?}");
        for message in &expedite {
            assert_eq!(
                message.suggested_date,
                first.map(|d| d.max(s.snapshot_date))
            );
            assert!(message.scheduled_date > message.suggested_date);
        }
        let none = |action| messages.iter().all(|m| m.action_type != action);
        if first.is_some() {
            assert!(none(ActionType::Cancel), "{messages:?}");
        }
        if order.supply_type == SupplyType::PurchaseOrderLine
            && let Some(first) = first
            && order.available_date > Some(first.max(s.snapshot_date))
        {
            assert_eq!(expedite.len(), 1, "{order:?} {messages:?}");
        }
    }
    assert!(messages.is_empty(), "{messages:?}");
}

/// No other need gets its units later than without the rule, except on time. A job waits only
/// for an open order that comes early enough for its real need. And no job gets a new lot
/// while such an order is free.
#[test]
fn nobody_else_waits_and_no_real_shortage_waits() {
    let plants = if cfg!(debug_assertions) {
        3_000
    } else {
        30_000
    };
    let (mut kept, mut waiting) = (0, 0);
    let mut units = [Decimal::ZERO; 2];
    for seed in 0..plants {
        let mut g = Random(seed * 7 + 1);
        let list = |g: &mut Random, count: u32, first: i32, days: u32| -> Vec<_> {
            let count = g.take(count);
            let rows = (0..count).map(|_| (1 + g.take(16), first + g.take(days)));
            rows.collect()
        };
        let mut rows = Rows {
            jobs: list(&mut g, 4, 0, 14),
            pump_sales: list(&mut g, 5, 2, 38),
            motor_sales: list(&mut g, 4, 1, 38),
            purchases: list(&mut g, 5, 1, 34),
            stock: (g.take(3) * 8, g.take(3) * 6),
            safety_stock: (g.take(2) * 8, g.take(3) * 4),
            lead_days: 1 + u32::try_from(g.take(10)).unwrap(),
        };
        rows.jobs.sort_unstable_by_key(|job| (job.1, job.0));
        let mut s = rows.build();
        if g.take(3) == 0 {
            add_vendor(&mut s, 1 + rows.lead_days / 3);
        }
        // The hours of the new pump lots would move their needs after the netting.
        let stations = &mut s.capacity.as_mut().unwrap().work_centers;
        stations.get_mut(&key("M")).unwrap().unlimited = true;
        s.policies[1].combine_days = [0, 1, 7][usize::try_from(g.take(3)).unwrap()];
        if g.take(3) == 0 && rows.stock.1 > 0 {
            // The motors in stock expire.
            let motors = &mut s.opening_stock[1];
            let old = ExpiringStock {
                free_qty: std::mem::take(&mut motors.free_qty),
                last_usable_date: day(g.take(20)),
            };
            motors.expiring.insert(key("old"), old);
        }
        for order in &mut s.supplies[rows.jobs.len()..] {
            if g.take(4) == 0 {
                order.supply_type = SupplyType::FirmPlannedOrder;
                order.firm_planned_order_type = Some(OrderType::Purchase);
                order.vendor_id = None;
            }
        }
        let [with, without] = [s.clone(), without_plan_days(&s)].map(|s| plan(&s).unwrap());
        assert_books(&s, &with);
        let motors =
            |r: &PlanningResult| -> Decimal { motor_lots(r).iter().map(|lot| lot.0).sum() };
        let new = [motors(&with), motors(&without)];
        assert!(new[0] <= new[1], "seed {seed}: {new:?} {rows:?}");
        kept += u64::from(new[0] < new[1]);
        units[0] += new[0];
        units[1] += new[1];
        assert_eq!(with.requirements.len(), without.requirements.len());
        // Only this job uses motors, so a free purchase means a second order.
        let lots = with.planned_orders.iter();
        let only_the_job = rows.jobs.len() == 1
            && rows.motor_sales.is_empty()
            && rows.safety_stock == (0, 0)
            && lots.clone().all(|lot| lot.node.item_id == key("motor"));
        for (row, base) in with.requirements.iter().zip(&without.requirements) {
            assert_eq!((&row.demand, row.need_date), (&base.demand, base.need_date));
            if row.node.item_id != key("motor") {
                continue;
            }
            let job = match &row.enables_supply {
                Some(EnabledSupply::WorkOrder(id)) => {
                    let job = s.supplies.iter().position(|order| order.id == *id);
                    Some(last_start(&with, &rows, id, job.unwrap()))
                }
                _ => None,
            };
            if !served_on_time(row) && is_later(row, base) {
                let start = job.expect("only a job waits");
                let coverage = row.projected_coverage_date.unwrap();
                assert!(
                    start.is_none_or(|last| coverage <= last),
                    "seed {seed}: {row:?} {rows:?}"
                );
                waiting += 1;
            }
            let pegs = with
                .peggings
                .iter()
                .filter(|peg| peg.requirement_id == row.id);
            let new_lot = pegs
                .clone()
                .any(|peg| matches!(peg.supply, SupplyRef::Planned(_)));
            if only_the_job
                && new_lot
                && let Some(last) = job.flatten()
            {
                let days = (row.need_date, last);
                assert!(
                    !free_purchase(&s, &with, days),
                    "seed {seed}: {row:?} {rows:?}"
                );
            }
        }
    }
    eprintln!("{kept} plants with fewer units, {waiting} jobs wait, units {units:?}");
    assert!(
        kept > plants / 20 && waiting > plants / 20,
        "{kept} {waiting}"
    );
}

/// A sale of a made part that is on time without the rule stays on time, and MRP orders fewer
/// units. New lots of this part wait for their own parts, which the netting does not know.
#[test]
fn a_sale_of_a_made_part_almost_never_waits() {
    let plants = if cfg!(debug_assertions) {
        3_000
    } else {
        30_000
    };
    let mut units = [Decimal::ZERO; 2];
    let (mut sales, mut late) = (0, Vec::new());
    for seed in 0..plants {
        let mut g = Random(seed * 11 + 5);
        let list = |g: &mut Random, count: u32, first: i32, days: u32| -> Vec<_> {
            let count = g.take(count);
            let rows = (0..count).map(|_| (1 + g.take(16), first + g.take(days)));
            rows.collect()
        };
        let levels = Levels {
            pump_jobs: list(&mut g, 4, 0, 14),
            frame_jobs: list(&mut g, 4, 0, 24),
            pump_sales: list(&mut g, 5, 2, 38),
            frame_sales: list(&mut g, 4, 1, 38),
            purchases: list(&mut g, 5, 1, 34),
            lead_days: 1 + u32::try_from(g.take(20)).unwrap(),
            open_motors: g.take(2) == 0,
        };
        let mut s = levels.build();
        let stations = &mut s.capacity.as_mut().unwrap().work_centers;
        stations.get_mut(&key("M")).unwrap().unlimited = true;
        for policy in &mut s.policies {
            policy.combine_days = [0, 1, 7][usize::try_from(g.take(3)).unwrap()];
        }
        if g.take(3) == 0 {
            // The safety stock of pumps expires.
            s.policies[0].safety_stock_qty = 8.into();
            let mut b = SnapshotBuilder::default();
            let pump = b.item("pump");
            b.free_stock(&pump, 0);
            s.opening_stock = b.build().opening_stock;
            let old = ExpiringStock {
                free_qty: 8.into(),
                last_usable_date: day(g.take(20)),
            };
            s.opening_stock[0].expiring.insert(key("old"), old);
        }
        for order in &mut s.supplies {
            if order.supply_type == SupplyType::PurchaseOrderLine && g.take(3) == 0 {
                order.supply_type = SupplyType::FirmPlannedOrder;
                order.firm_planned_order_type = Some(OrderType::Purchase);
                order.vendor_id = None;
            }
        }
        let [with, without] = [s.clone(), without_plan_days(&s)].map(|s| plan(&s).unwrap());
        assert_books(&s, &with);
        for (total, result) in units.iter_mut().zip([&with, &without]) {
            let lots = result.planned_orders.iter();
            *total += lots.map(|lot| lot.quantity).sum::<Decimal>();
        }
        let on_time = |result: &PlanningResult| -> Vec<_> {
            let rows = result.requirements.iter();
            let rows = rows.filter(|row| row.node.item_id == key("frame"));
            let sales = rows.filter(|row| row.enables_supply.is_none() && served_on_time(row));
            sales.map(|row| row.demand.clone()).collect()
        };
        let own = on_time(&with);
        for sale in on_time(&without) {
            sales += 1;
            if !own.contains(&sale) {
                late.push(format!("seed {seed}: {sale:?} {levels:?}"));
            }
        }
    }
    eprintln!(
        "units of all new lots {units:?}, {} of {sales} late",
        late.len()
    );
    assert!(units[0] < units[1]);
    // An open job counts from its planned day, also if its own parts are late. So the units
    // that stay for a sale can belong to a later job. This is rare.
    assert!(late.len() * 10_000 <= sales, "{late:#?}");
}

//! The check between two MRP runs, on small invented plans.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use mrp_core::OrderType;
use rust_decimal::Decimal;
use sim_core::fixture::changes::{
    Change, Field, Hours, NeedView, OrderView, PegView, Place, PlanView, Progress, Reason, User,
    changes,
};
use sim_core::fixture::date;

/// Days from the release to the receipt of every order.
const LEAD: u32 = 1;

/// A plan with one line for each order.
#[derive(Clone)]
struct Plan {
    day: u32,
    planned: Vec<OrderView>,
    released: Vec<OrderView>,
    needs: Vec<NeedView>,
    pegs: Vec<PegView>,
    open_hours: Hours,
}

fn place(item: &str) -> Place {
    (item.to_owned(), "main".to_owned())
}

impl Plan {
    fn new(day: u32) -> Self {
        Self {
            day,
            planned: Vec::new(),
            released: Vec::new(),
            needs: Vec::new(),
            pegs: Vec::new(),
            open_hours: Hours::new(),
        }
    }

    fn need(&mut self, item: &str, user: User, day: u32) -> String {
        let id = (self.needs.len() + 1).to_string();
        self.needs.push(NeedView {
            id: id.clone(),
            place: place(item),
            need_date: date(day),
            user,
        });
        id
    }

    /// Adds a work order for a sale. It ends on the need date.
    fn lot(&mut self, id: &str, item: &str, sale: &str, quantity: u32, day: u32) -> &mut OrderView {
        self.lot_of(id, item, User::Sale(sale.to_owned()), quantity, (day, day))
    }

    /// Adds a work order with a receipt day and a need day.
    fn lot_of(
        &mut self,
        id: &str,
        item: &str,
        user: User,
        quantity: u32,
        (receipt, need): (u32, u32),
    ) -> &mut OrderView {
        let need = self.need(item, user, need);
        self.pegs.push(PegView {
            need,
            order: id.to_owned(),
            quantity: quantity.into(),
        });
        let release = receipt.saturating_sub(LEAD);
        self.planned.push_mut(OrderView {
            id: id.to_owned(),
            place: place(item),
            order_type: OrderType::Work,
            source: "route".to_owned(),
            quantity: quantity.into(),
            release_date: date(release),
            receipt_date: date(receipt),
            due_at: date(receipt).into(),
            parts: BTreeMap::from([("wire@main".to_owned(), Decimal::from(quantity))]),
            hours: BTreeMap::from([(("machine".to_owned(), date(release)), 3_600)]),
            split_index: 1,
            need_date: None,
            group_need: None,
            needed: Decimal::ZERO,
            needs: BTreeSet::new(),
            users: BTreeSet::new(),
            lot: 0,
        })
    }

    /// Turns the last planned order into a real one.
    fn release(&mut self) {
        self.released.extend(self.planned.pop());
    }

    fn view(&self) -> PlanView {
        let mut waiting: Vec<_> = self.planned.iter().chain(&self.released).collect();
        waiting.sort_by_key(|order| (order.due_at, order.place.clone(), order.id.clone()));
        PlanView::new(
            date(self.day),
            (self.planned.clone(), self.released.clone()),
            &self.needs,
            &self.pegs,
            waiting.iter().map(|order| order.id.clone()).collect(),
            self.open_hours.clone(),
        )
    }
}

fn check(before: &Plan, after: &Plan) -> Vec<Change> {
    changes(&before.view(), &after.view(), &Progress::default())
}

/// Returns the changed values with the old value, the new value and the reason.
fn rows(found: &[Change]) -> Vec<(Field, &str, &str, Reason)> {
    let rows = found.iter();
    rows.map(|row| (row.field, row.old.as_str(), row.new.as_str(), row.reason))
        .collect()
}

fn two_pumps(day: u32) -> Plan {
    let mut plan = Plan::new(day);
    plan.lot("1", "pump", "sale 1", 5, 10);
    plan.lot("2", "pump", "sale 2", 5, 20);
    plan
}

#[test]
fn new_identifiers_are_no_difference() {
    let before = two_pumps(0);
    let mut after = Plan::new(1);
    after.lot("7", "pump", "sale 2", 5, 20);
    after.lot("8", "pump", "sale 1", 5, 10);
    assert_eq!(check(&before, &after), []);
}

#[test]
fn a_moved_release_date_is_a_difference() {
    let before = two_pumps(0);
    let mut after = two_pumps(1);
    after.planned[1].release_date = date(15);
    let found = check(&before, &after);
    assert_eq!(
        rows(&found),
        [(Field::Release, "2026-01-24", "2026-01-20", Reason::Unknown)]
    );
    assert_eq!(found[0].order, "pump@main for sale 2, lot 1");
    assert_eq!(found[0].date, date(1));
}

#[test]
fn a_moved_sale_explains_the_new_dates() {
    let before = two_pumps(0);
    let mut after = Plan::new(1);
    after.lot("1", "pump", "sale 1", 5, 10);
    after.lot("2", "pump", "sale 2", 5, 22);
    let found = check(&before, &after);
    assert_eq!(
        rows(&found),
        [
            (
                Field::Release,
                "2026-01-24",
                "2026-01-26",
                Reason::MovedNeed
            ),
            (
                Field::Receipt,
                "2026-01-25",
                "2026-01-27",
                Reason::MovedNeed
            ),
        ]
    );
}

#[test]
fn a_part_follows_its_product_to_the_first_reason() {
    let plan = |day: u32, pump: u32| {
        let mut plan = Plan::new(day);
        plan.lot_of("1", "pump", User::Sale("sale 1".into()), 5, (pump, 30));
        plan.lot_of(
            "2",
            "motor",
            User::Order("1".into()),
            5,
            (pump - 1, pump - 1),
        );
        plan
    };
    // The day of the pump is over, so the pump moves. The motor moves only with it.
    let found = check(&plan(10, 11), &plan(11, 15));
    let of = |item: &str| {
        let row = found.iter().find(|row| row.place.0 == item);
        row.map(|row| (row.reason, row.root))
    };
    assert_eq!(of("pump"), Some((Reason::NewDay, Reason::NewDay)));
    assert_eq!(of("motor"), Some((Reason::MovedNeed, Reason::NewDay)));
}

#[test]
fn a_changed_quantity_names_the_units_or_the_need() {
    let before = two_pumps(0);
    let mut after = Plan::new(1);
    after.lot("1", "pump", "sale 1", 5, 10);
    after.lot("2", "pump", "sale 2", 8, 20);
    assert_eq!(
        rows(&check(&before, &after)),
        [(Field::Quantity, "5", "8", Reason::Units)]
    );

    // The second lot also serves a new sale.
    let mut after = after.clone();
    let need = after.need("pump", User::Sale("sale 3".into()), 20);
    after.pegs.push(PegView {
        need,
        order: "2".into(),
        quantity: 3.into(),
    });
    let found = check(&before, &after);
    assert_eq!(rows(&found), [(Field::Quantity, "5", "8", Reason::NewNeed)]);
    assert_eq!(found[0].detail, "the order now also serves sale 3");
}

#[test]
fn a_split_order_and_a_joined_order_are_one_difference() {
    let mut one = Plan::new(0);
    one.lot("1", "pump", "sale 1", 10, 10);
    let mut two = Plan::new(1);
    two.lot("1", "pump", "sale 1", 6, 10);
    two.lot("2", "pump", "sale 1", 4, 10);
    let split = check(&one, &two);
    assert_eq!(split.len(), 1);
    assert_eq!(
        (split[0].field, split[0].old.as_str()),
        (Field::Split, "10")
    );
    assert_eq!(split[0].new, "4 + 6");

    let joined = check(&two, &one);
    assert_eq!(joined.len(), 1);
    assert_eq!(
        (joined[0].field, joined[0].new.as_str()),
        (Field::Joined, "10")
    );
    assert_eq!(joined[0].old, "4 + 6");
}

#[test]
fn vanished_and_new_orders_are_differences() {
    let before = two_pumps(0);
    let mut after = Plan::new(1);
    after.lot("1", "pump", "sale 1", 5, 10);
    let found = check(&before, &after);
    assert_eq!(
        rows(&found),
        [(Field::Vanished, "5", "-", Reason::VanishedNeed)]
    );
    assert_eq!(found[0].order, "pump@main for sale 2, lot 1");
    assert_eq!(
        rows(&check(&after, &before)),
        [(Field::New, "-", "5", Reason::NewNeed)]
    );

    // A canceled sale and a new sale are two orders and not one order that moved.
    after.lot("2", "pump", "sale 3", 5, 24);
    assert_eq!(
        rows(&check(&before, &after)),
        [
            (Field::Vanished, "5", "-", Reason::VanishedNeed),
            (Field::New, "-", "5", Reason::NewNeed),
        ]
    );
}

#[test]
fn a_second_source_is_a_difference() {
    let before = two_pumps(0);
    let mut after = two_pumps(1);
    after.planned[0].source = "second route".to_owned();
    let found = check(&before, &after);
    let row = (
        Field::Source,
        "Work route",
        "Work second route",
        Reason::Unknown,
    );
    assert_eq!(rows(&found), [row]);
}

#[test]
fn lots_that_only_change_their_needs_are_no_difference() {
    let before = two_pumps(0);
    let mut after = Plan::new(1);
    // The early lot now belongs to the second sale and the late lot to the first one.
    after.lot_of("1", "pump", User::Sale("sale 2".into()), 5, (10, 20));
    after.lot_of("2", "pump", User::Sale("sale 1".into()), 5, (20, 10));
    assert_eq!(check(&before, &after), []);

    // One of them also moves by a day, so the exchange is not complete.
    after.planned[0].receipt_date = date(11);
    assert!(!check(&before, &after).is_empty());
}

#[test]
fn a_lot_for_another_open_need_is_the_same_lot() {
    let stock = |plan: &mut Plan, sale: &str, day| {
        plan.need("pump", User::Sale(sale.into()), day);
    };
    // Stock covers one sale and the lot covers the other one. Then they change places.
    let mut before = Plan::new(0);
    stock(&mut before, "sale 1", 10);
    before.lot_of("1", "pump", User::Sale("sale 2".into()), 5, (9, 12));
    let mut after = Plan::new(1);
    after.lot_of("1", "pump", User::Sale("sale 1".into()), 5, (8, 10));
    stock(&mut after, "sale 2", 12);
    let found = check(&before, &after);
    let fields: Vec<_> = found.iter().map(|row| row.field).collect();
    assert_eq!(fields, [Field::Release, Field::Receipt]);
    assert!(found.iter().all(|row| row.reason == Reason::Group));
}

/// A chain of products with lots that cover the rest of the last need and a part of the next one.
///
/// Planned losses make such lots. Each lot serves two lots of the level above.
fn shared_lots(day: u32, levels: u32, lots: u32) -> Plan {
    let mut plan = Plan::new(day);
    let name = |level: u32, lot: u32| format!("{level}/{lot}");
    for level in 0..levels {
        let first = plan.needs.len();
        for lot in 0..lots {
            let user = match level.checked_sub(1) {
                Some(above) => User::Order(name(above, lot)),
                None => User::Sale(format!("sale {lot}")),
            };
            let item = format!("item {level}");
            plan.lot_of(&name(level, lot), &item, user, 5, (100, 100));
        }
        let earlier: Vec<_> = plan.needs[first..]
            .iter()
            .map(|need| need.id.clone())
            .collect();
        for (need, lot) in earlier.into_iter().zip(1..lots) {
            plan.pegs.push(PegView {
                need,
                order: name(level, lot),
                quantity: 1.into(),
            });
        }
    }
    plan
}

/// The number of ways from a lot to the sales doubles at each level. If the check follows each
/// way, this test does not end.
#[test]
fn lots_with_shared_needs_name_each_sale_once() {
    let (before, mut after) = (shared_lots(0, 30, 40), shared_lots(1, 30, 40));
    let view = before.view();
    let last = view.planned.iter().find(|order| order.id == "29/35");
    let last = last.expect("the last lot is in the plan");
    // One more sale for each level.
    assert_eq!(last.needs.len(), 31);
    let start = "sale 5 > item 0@main > item 1@main";
    assert!(last.needs.iter().any(|need| need.starts_with(start)));
    assert!(
        last.needs
            .iter()
            .all(|need| need.ends_with(" > item 28@main"))
    );
    assert_eq!(view.open_needs[&place("item 29")].len(), 40);
    assert_eq!(check(&before, &after), []);

    // One lot becomes larger. Its needs are the same.
    let changed = after.planned.iter_mut().find(|order| order.id == "29/35");
    changed.expect("the same lot").quantity = 6.into();
    let found = check(&before, &after);
    assert_eq!(rows(&found), [(Field::Quantity, "5", "6", Reason::Unknown)]);
}

/// The order with the most common needs is the partner, whatever comes first. An order without
/// a partner belongs to the first pair with a common need.
#[test]
fn the_most_common_needs_find_the_partner() {
    let plan = |day: u32, lots: &[(&str, u32, &[&str])]| {
        let mut plan = Plan::new(day);
        for (id, quantity, sales) in lots {
            for sale in *sales {
                let need = plan.need("pump", User::Sale((*sale).to_owned()), 10);
                plan.pegs.push(PegView {
                    need,
                    order: (*id).to_owned(),
                    quantity: 1.into(),
                });
            }
            let lot = plan.lot_of(
                id,
                "pump",
                User::Sale(sales[0].to_owned()),
                *quantity,
                (10, 10),
            );
            lot.id = (*id).to_owned();
        }
        plan
    };
    let before = plan(
        0,
        &[("1", 10, &["a", "b", "c", "d"]), ("2", 11, &["e", "f"])],
    );
    let after = plan(
        1,
        &[
            ("1", 1, &["a"]),
            ("2", 2, &["d", "e"]),
            ("3", 7, &["b", "c"]),
            ("4", 12, &["e", "f", "g"]),
        ],
    );
    let found = check(&before, &after);
    assert_eq!(
        rows(&found),
        [
            (Field::Split, "10", "7 + 1 + 2", Reason::VanishedNeed),
            (Field::Quantity, "11", "12", Reason::NewNeed),
        ]
    );
}

fn progress(released: &[(&str, &str)], finished: &[&str]) -> Progress {
    Progress {
        released: released
            .iter()
            .map(|(lot, order)| ((*lot).to_owned(), (*order).to_owned()))
            .collect(),
        finished: finished.iter().map(|id| (*id).to_owned()).collect(),
        ..Progress::default()
    }
}

#[test]
fn a_released_order_keeps_item_quantity_parts_and_due_date() {
    let before = two_pumps(0).view();
    let mut after = Plan::new(1);
    after.lot("1", "pump", "sale 2", 5, 20);
    after.lot("WO-1", "pump", "sale 1", 5, 10);
    after.release();
    let released = progress(&[("1", "WO-1")], &[]);
    assert_eq!(changes(&before, &after.view(), &released), []);

    // The source, the site and the dates come from the plan that released the order.
    type Change = fn(&mut OrderView);
    let others: [(Field, Change); 4] = [
        (Field::Source, |row| row.source = "other".to_owned()),
        (Field::Item, |row| row.place.1 = "east".to_owned()),
        (Field::Release, |row| row.release_date = date(3)),
        (Field::Receipt, |row| row.receipt_date = date(4)),
    ];
    for (field, change) in others {
        let mut other = after.clone();
        change(&mut other.released[0]);
        let found = changes(&before, &other.view(), &released);
        let fields: Vec<_> = found.iter().map(|row| row.field).collect();
        assert_eq!(fields, [field]);
        // A purchase of a group can go out before its own release date.
        let mut purchase = (before.clone(), other);
        purchase.0.planned[0].order_type = OrderType::Purchase;
        purchase.1.released[0].order_type = OrderType::Purchase;
        let found = changes(&purchase.0, &purchase.1.view(), &released);
        assert_eq!(found.is_empty(), field == Field::Release);
    }
    let order = &mut after.released[0];
    order.quantity = 4.into();
    order.due_at = date(12).into();
    order.parts.insert("wire@main".into(), 4.into());
    let found = changes(&before, &after.view(), &released);
    let fields: Vec<_> = found.iter().map(|row| row.field).collect();
    assert_eq!(fields, [Field::Quantity, Field::Parts, Field::Due]);
    assert_eq!(found[0].order, "pump@main for sale 1, lot 1 (released)");
    assert_eq!(
        (found[1].old.as_str(), found[1].new.as_str()),
        ("5 wire@main", "4 wire@main")
    );

    // The same rule holds between two later runs.
    let changed = after.clone();
    after.released[0].quantity = 5.into();
    let later = changes(&after.view(), &changed.view(), &Progress::default());
    assert_eq!(rows(&later), [(Field::Quantity, "5", "4", Reason::Unknown)]);
}

#[test]
fn a_loss_explains_only_fewer_units_and_parts_of_its_order() {
    let mut before = Plan::new(0);
    for (id, sale, day) in [("WO-1", "sale 1", 10), ("WO-2", "sale 2", 20)] {
        before.lot(id, "pump", sale, 5, day);
        before.release();
    }
    for order in &mut before.released {
        order.parts.insert("wire@main".into(), 5.into());
    }
    let mut after = before.clone();
    for order in &mut after.released {
        order.quantity = 4.into();
        order.parts.insert("wire@main".into(), 4.into());
        order.receipt_date = date(12);
    }
    let progress = Progress {
        reduced: ["WO-1".to_owned()].into(),
        ..Progress::default()
    };
    let found = changes(&before.view(), &after.view(), &progress);
    let of = |sale: &str| -> Vec<_> {
        let rows = found.iter().filter(|row| row.order.contains(sale));
        rows.map(|row| (row.field, row.reason)).collect()
    };
    assert_eq!(
        of("sale 1"),
        [
            (Field::Quantity, Reason::Loss),
            (Field::Parts, Reason::Loss),
            (Field::Receipt, Reason::Unknown),
        ]
    );
    assert!(of("sale 2").iter().all(|row| row.1 == Reason::Unknown));
    assert_eq!(of("sale 2").len(), 3);
    // A loss never makes an order larger.
    let found = changes(&after.view(), &before.view(), &progress);
    assert!(found.iter().all(|row| row.reason == Reason::Unknown));
}

#[test]
fn a_released_order_ends_only_if_the_factory_ended_it() {
    let mut before = Plan::new(0);
    before.lot("WO-1", "pump", "sale 1", 5, 10);
    before.release();
    let empty = Plan::new(1).view();
    let done = progress(&[], &["WO-1"]);
    assert_eq!(changes(&before.view(), &empty, &done), []);
    let lost = changes(&before.view(), &empty, &Progress::default());
    assert_eq!(rows(&lost), [(Field::Vanished, "5", "-", Reason::Unknown)]);
    let appeared = changes(&empty, &before.view(), &Progress::default());
    assert_eq!(rows(&appeared), [(Field::New, "-", "5", Reason::Unknown)]);
}

#[test]
fn waiting_work_changes_its_order_with_the_due_time() {
    let before = two_pumps(0);
    let mut after = two_pumps(1);
    after.planned[1].due_at = date(8).into();
    let found = check(&before, &after);
    assert_eq!(
        rows(&found),
        [(Field::Priority, "2 of 2", "1 of 2", Reason::DueTime)]
    );
    assert!(
        found[0].detail.contains("sale 2, lot 1 moved from"),
        "{found:?}"
    );

    // A released job and a planned order wait in the same list.
    let mut before = two_pumps(0);
    before.release();
    let mut after = before.clone();
    after.day = 1;
    after.released[0].due_at = date(8).into();
    let fields: Vec<_> = check(&before, &after).iter().map(|row| row.field).collect();
    assert_eq!(fields, [Field::Due, Field::Priority]);
}

#[test]
fn equal_due_times_need_an_equal_order_too() {
    let plan = |day: u32, first: &str, second: &str| {
        let mut plan = Plan::new(day);
        // The identifier is the last sort key of these invented plans.
        plan.lot(first, "pump", "sale 1", 5, 10);
        plan.lot(second, "pump", "sale 2", 6, 10);
        plan
    };
    let found = check(&plan(0, "1", "2"), &plan(1, "2", "1"));
    assert_eq!(
        rows(&found),
        [(Field::Priority, "2 of 2", "1 of 2", Reason::SortKey)]
    );
    // Equal orders have no order among each other.
    let mut before = Plan::new(0);
    before.lot("1", "pump", "sale 1", 5, 10);
    before.lot("2", "pump", "sale 2", 5, 10);
    let mut after = Plan::new(1);
    after.lot("2", "pump", "sale 1", 5, 10);
    after.lot("1", "pump", "sale 2", 5, 10);
    assert_eq!(check(&before, &after), []);
}

#[test]
fn an_equal_order_that_ended_changes_no_place() {
    // Two equal pumps and a gate wait with one due time. The gate has its place between them.
    let plan = |day: u32, ids: &[&str]| {
        let mut plan = Plan::new(day);
        for id in ids {
            let (item, sale) = match *id {
                "1" => ("pump", "sale 1"),
                "2" => ("gate", "sale 2"),
                _ => ("pump", "sale 3"),
            };
            plan.lot(id, item, sale, 5, 10);
            plan.release();
        }
        let mut view = plan.view();
        view.waiting = ids.iter().map(|id| (*id).to_owned()).collect();
        view
    };
    let ended = Progress {
        finished: BTreeSet::from(["1".to_owned()]),
        ..Progress::default()
    };
    let before = plan(0, &["1", "2", "3"]);
    assert_eq!(changes(&before, &plan(1, &["2", "3"]), &ended), []);
    // The gate and the last pump really changed their places.
    let found = changes(&before, &plan(1, &["3", "2"]), &ended);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].field, Field::Priority);
}

#[test]
fn equal_orders_for_other_needs_are_no_difference() {
    // Stock or released orders can cover a sale in one plan and not in the other.
    let plan = |day: u32, small: &str| {
        let mut plan = Plan::new(day);
        plan.lot("1", "pump", small, 6, 10);
        plan.lot("2", "pump", "sale 1", 12, 10);
        plan
    };
    let (mut before, after) = (plan(0, "sale 1"), plan(1, "sale 3"));
    let need = before.need("pump", User::Sale("sale 2".to_owned()), 10);
    before.pegs.push(PegView {
        need,
        order: "2".to_owned(),
        quantity: 1.into(),
    });
    assert_eq!(check(&before, &after), []);
    assert_eq!(check(&after, &before), []);
}

#[test]
fn hours_name_the_order_that_took_them() {
    let sale = |name: &str| User::Sale(name.to_owned());
    // The pump comes first, then the gate. One of them gets the last day.
    let mut before = Plan::new(0);
    before.lot_of("1", "pump", sale("sale 1"), 5, (20, 20));
    before.lot_of("2", "gate", sale("sale 2"), 5, (19, 20));
    let mut after = Plan::new(1);
    after.lot_of("1", "gate", sale("sale 2"), 5, (20, 20));
    after.lot_of("2", "pump", sale("sale 1"), 5, (19, 20));
    let found = check(&before, &after);
    let dates = |row: &&Change| row.field != Field::Priority;
    assert_eq!(found.iter().filter(dates).count(), 4);
    assert!(
        found.iter().all(|row| row.root == Reason::ItemOrder),
        "{found:?}"
    );

    // MRP handles the items in the same order, but released work has the last day.
    let mut after = Plan::new(1);
    after.lot_of("1", "pump", sale("sale 1"), 5, (19, 20));
    after.lot_of("2", "gate", sale("sale 2"), 5, (18, 20));
    let day: NaiveDate = date(19);
    after.open_hours.insert(("machine".into(), day), 28_800);
    let found = check(&before, &after);
    let of = |item: &str| {
        let row = found.iter().find(|row| row.place.0 == item);
        row.map(|row| (row.reason, row.root))
    };
    assert_eq!(of("pump"), Some((Reason::OpenHours, Reason::OpenHours)));
    assert_eq!(of("gate"), Some((Reason::OtherOrder, Reason::OpenHours)));
}

#[test]
fn more_seconds_on_a_shared_day_explain_a_moved_order() {
    let sale = |name: &str| User::Sale(name.to_owned());
    let day = |day: u32| ("machine".to_owned(), date(day));
    // Both orders work on day 19 in both plans. The gate gets less of it, so it starts earlier.
    let mut before = Plan::new(0);
    before.lot_of("1", "pump", sale("sale 1"), 5, (20, 20));
    let gate = before.lot_of("2", "gate", sale("sale 2"), 5, (20, 20));
    gate.hours = BTreeMap::from([(day(19), 7_200)]);
    let mut after = Plan::new(1);
    let pump = after.lot_of("1", "pump", sale("sale 1"), 6, (20, 20));
    pump.hours = BTreeMap::from([(day(19), 4_200)]);
    let gate = after.lot_of("2", "gate", sale("sale 2"), 5, (19, 20));
    gate.hours = BTreeMap::from([(day(18), 600), (day(19), 6_600)]);
    let of_gate = |found: &[Change]| {
        let rows = found.iter().filter(|row| row.place.0 == "gate");
        let rows = rows.filter(|row| row.field != Field::Priority);
        rows.map(|row| (row.reason, row.detail.clone()))
            .collect::<BTreeSet<_>>()
    };
    let text = "pump@main for sale 1, lot 1 has 70 minutes in place of 60 on machine on 2026-01-24";
    let expected = BTreeSet::from([(Reason::OtherOrder, text.to_owned())]);
    assert_eq!(of_gate(&check(&before, &after)), expected);

    // The way back: the pump leaves a part of the day.
    let text = "pump@main for sale 1, lot 1 has 60 minutes in place of 70 on machine on 2026-01-24";
    let expected = BTreeSet::from([(Reason::OtherOrder, text.to_owned())]);
    let mut again = before.clone();
    again.day = 2;
    assert_eq!(of_gate(&check(&after, &again)), expected);

    // Without another order, released work can have the seconds.
    for plan in [&mut before, &mut after] {
        plan.planned.remove(0);
        plan.needs.remove(0);
        plan.pegs.remove(0);
    }
    before.open_hours.insert(day(19), 3_600);
    after.open_hours.insert(day(19), 4_200);
    let reasons = of_gate(&check(&before, &after));
    assert!(
        reasons.iter().all(|row| row.0 == Reason::OpenHours) && reasons.len() == 1,
        "{reasons:?}"
    );
}

#[test]
fn a_split_across_need_dates_keeps_the_same_total() {
    let mut one = Plan::new(0);
    one.lot("1", "pump", "sale", 28, 30);
    let mut two = Plan::new(1);
    two.lot("1", "pump", "sale", 12, 9);
    two.lot("2", "pump", "sale", 16, 30);
    for (before, after, field) in [(&one, &two, Field::Split), (&two, &one, Field::Joined)] {
        let found = check(before, after);
        let change = found.iter().find(|c| c.field == field);
        assert_eq!(change.map(|c| c.reason), Some(Reason::Group), "{found:?}");
    }
}

#[test]
fn only_a_new_work_number_can_reverse_a_tie_between_waiting_jobs() {
    use sim_core::fixture::changes::{Day, release_changes};
    let day = |number, new_id: &str, due, released| {
        let mut p = Plan::new(number);
        p.lot("WO-1", "pump", "first", 5, 10);
        p.release();
        p.lot(new_id, "pump", "second", 6, due);
        if released {
            p.release();
        }
        Day {
            view: p.view(),
            progress: Progress::default(),
        }
    };
    let mut after = day(1, "WO-2", 10, true);
    after.progress = progress(&[("PLAN", "WO-2")], &[]);
    let before = day(0, "PLAN", 10, false);
    assert_ne!(before.view.waiting[0], "WO-1");
    assert_eq!(after.view.waiting[0], "WO-1");
    assert!(release_changes(&[before, after.clone()]).is_empty());

    let mut before = day(0, "PLAN", 11, false);
    before.view.waiting.reverse();
    after.view.released[1].due_at = date(11).into();
    after.view.released[1].receipt_date = date(11);
    after.view.released[1].release_date = date(11 - LEAD);
    let changes = release_changes(&[before, after]);
    assert!(changes.iter().any(|c| c.field == Field::Priority));

    let before = day(0, "WO-2", 10, true);
    let mut after = day(1, "WO-2", 10, true);
    after.view.waiting.reverse();
    let changes = release_changes(&[before, after]);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].field, Field::Priority);
}

#[test]
fn a_changed_due_time_shows_the_needs_on_both_sides_of_release() {
    use sim_core::fixture::changes::{Day, release_changes};
    let plan = |day, sale: &str, due| {
        let mut plan = Plan::new(day);
        let user = User::Sale(sale.to_owned());
        plan.lot_of("WO-1", "pump", user, 5, (10, due)).due_at = date(due).into();
        plan.release();
        Day {
            view: plan.view(),
            progress: Progress::default(),
        }
    };
    // Step B assigns the same five units to an earlier sale. The two
    // plans must show which sale lost them and which sale took them.
    let before = plan(0, "sale 1", 10);
    let after = plan(1, "sale 2", 8);
    let found = release_changes(&[before.clone(), after]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].field, Field::Due);
    assert_eq!(
        found[0].old,
        format!("{} 00:00:00 for {{\"sale 1\"}}", date(10))
    );
    assert_eq!(
        found[0].new,
        format!("{} 00:00:00 for {{\"sale 2\"}}", date(8))
    );

    // An arbitrary move with the same peg must still fail the stability check.
    let mut same = plan(1, "sale 1", 10);
    same.view.released[0].due_at = date(8).into();
    let found = release_changes(&[before, same]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].field, Field::Due);
    assert!(found[0].new.contains("sale 1"));
}

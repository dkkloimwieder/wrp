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

fn progress(released: &[(&str, &str)], finished: &[&str]) -> Progress {
    Progress {
        released: released
            .iter()
            .map(|(lot, order)| ((*lot).to_owned(), (*order).to_owned()))
            .collect(),
        finished: finished.iter().map(|id| (*id).to_owned()).collect(),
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

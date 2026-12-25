//! The check between two MRP runs: what changed although it must not change.
//!
//! The rule compares three things.
//!
//! - An order that was not released and is still not released keeps its source, quantity,
//!   release date and receipt date.
//! - A released order keeps its item, site, source, quantity, parts, release date, receipt
//!   date and due time. This starts with the planned order that became real. Only the release
//!   date of a purchase can change, because the purchases of a group go out together.
//! - The waiting work keeps its order by priority.
//!
//! # How an order finds itself in the next run
//!
//! Each run gives planned orders new identifiers. A real order keeps its identifier, and the
//! factory reports which planned order became real and which real order ended. For the
//! others, the check looks only at orders of the same item and site. It pairs them in steps.
//!
//! 1. The same needs and the same values.
//! 2. The same needs. If one need has several lots, they have numbers by receipt date,
//!    release date and quantity. The same number belongs together.
//! 3. Some common needs, first the orders with the most.
//! 4. No common need, but the same values.
//! 5. The same quantity, if the needs of the first order are still open and the needs of the
//!    second one were open before. The lot only went to another need of the same item.
//!
//! A need is a sale with the products between the sale and the order, for example
//! `sale 2 > gate > ring`. An order without a partner is split off, joined, new or vanished.
//! It is split off or joined if its needs also belong to another order of the pair.
//!
//! Two orders of one item with the same values are the same for the plant. So if two or
//! more orders only exchange their values, there is no difference. If all planned orders of an
//! item keep their values, there is also no difference, whatever needs they serve.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use chrono::{NaiveDate, NaiveDateTime};
use mrp_core::OrderType;
use rust_decimal::Decimal;

mod pairs;
use pairs::{Group, values};

/// Item number and site number.
pub type Place = (String, String);

/// Seconds of work by station number and date.
pub type Hours = BTreeMap<(String, NaiveDate), i64>;

/// One order of a plan with business names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderView {
    /// Identifier in this run, or the durable identifier of a real order.
    pub id: String,
    /// Item number and site number.
    pub place: Place,
    /// Purchase, work or transfer.
    pub order_type: OrderType,
    /// Identifier of the source.
    pub source: String,
    /// Good units.
    pub quantity: Decimal,
    /// Release date.
    pub release_date: NaiveDate,
    /// Receipt date.
    pub receipt_date: NaiveDate,
    /// Due time in the scheduler, or the promised date of a purchase or a transfer.
    pub due_at: NaiveDateTime,
    /// Units of each part of a work order.
    pub parts: BTreeMap<String, Decimal>,
    /// Hours that MRP booked for this planned order.
    pub hours: Hours,
    /// Position in the lots of one group of needs, from one. Zero for a real order.
    pub split_index: u32,
    /// First date on which a need takes units of this order. [PlanView::new] finds it.
    pub need_date: Option<NaiveDate>,
    /// First need date of all lots of the group. MRP plans every lot for this date.
    /// [PlanView::new] finds it.
    pub group_need: Option<NaiveDate>,
    /// Units that the needs take. [PlanView::new] finds them.
    pub needed: Decimal,
    /// Sales with the path of products. [PlanView::new] finds them.
    pub needs: BTreeSet<String>,
    /// Orders that use the units directly. [PlanView::new] finds them.
    pub users: BTreeSet<String>,
    /// Number among the orders of the item with the same needs. [PlanView::new] finds it.
    pub lot: usize,
}

impl fmt::Display for OrderView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let needs: Vec<_> = self.needs.iter().map(String::as_str).collect();
        let needs = if needs.is_empty() {
            "nothing".to_owned()
        } else {
            needs.join(" + ")
        };
        let (item, site) = &self.place;
        write!(f, "{item}@{site} for {needs}, lot {}", self.lot)
    }
}

/// Who needs the units of a [NeedView].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum User {
    /// A sale, by its name.
    Sale(String),
    /// An order that uses a part or sends goods, by [OrderView::id].
    Order(String),
}

/// One need of a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedView {
    /// Number in this run.
    pub id: String,
    /// Item number and site number.
    pub place: Place,
    /// Date of the need.
    pub need_date: NaiveDate,
    /// Who needs the units.
    pub user: User,
}

/// Units that a plan gives from an order to a need. Stock is not in the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PegView {
    /// [NeedView::id].
    pub need: String,
    /// [OrderView::id].
    pub order: String,
    /// Units.
    pub quantity: Decimal,
}

/// One plan as the check sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanView {
    /// Date of the plan.
    pub date: NaiveDate,
    /// Planned orders.
    pub planned: Vec<OrderView>,
    /// Real orders that have not ended.
    pub released: Vec<OrderView>,
    /// Work without a started operation, first the one that the scheduler places first.
    pub waiting: Vec<String>,
    /// Hours of real orders that MRP found before it planned.
    pub open_hours: Hours,
    /// Items in the order in which MRP handled them. [PlanView::new] finds it.
    pub item_order: Vec<Place>,
    /// Need date of each open sale. [PlanView::new] finds it.
    pub sales: BTreeMap<String, NaiveDate>,
    /// Open needs of each item, with the path of products. [PlanView::new] finds them.
    pub open_needs: BTreeMap<Place, BTreeSet<String>>,
}

impl PlanView {
    /// Completes the rows of one plan. Give the planned orders and the needs in the order
    /// of their numbers.
    ///
    /// MRP numbers the needs of an item when it handles this item. So the numbers show the
    /// order of the items.
    pub fn new(
        date: NaiveDate,
        mut orders: (Vec<OrderView>, Vec<OrderView>),
        needs: &[NeedView],
        pegs: &[PegView],
        waiting: Vec<String>,
        open_hours: Hours,
    ) -> Self {
        let mut item_order: Vec<Place> = Vec::new();
        for need in needs {
            if !item_order.contains(&need.place) {
                item_order.push(need.place.clone());
            }
        }
        let sales = needs.iter().filter_map(|need| match &need.user {
            User::Sale(name) => Some((name.clone(), need.need_date)),
            User::Order(_) => None,
        });
        let sales = sales.collect();
        let places: BTreeMap<_, _> = orders
            .0
            .iter()
            .chain(&orders.1)
            .map(|order| (order.id.clone(), order.place.clone()))
            .collect();
        let rows: BTreeMap<_, _> = needs.iter().map(|need| (need.id.as_str(), need)).collect();
        let mut users = BTreeMap::<&str, Vec<(&NeedView, Decimal)>>::new();
        for peg in pegs {
            let row = (rows[peg.need.as_str()], peg.quantity);
            users.entry(&peg.order).or_default().push(row);
        }
        let mut open_needs = BTreeMap::<Place, BTreeSet<String>>::new();
        for need in needs {
            let row = open_needs.entry(need.place.clone()).or_default();
            row.extend(paths(&need.user, &users, &places));
        }
        for order in orders.0.iter_mut().chain(&mut orders.1) {
            let rows = users.get(order.id.as_str()).map_or(&[][..], Vec::as_slice);
            order.need_date = rows.iter().map(|(need, _)| need.need_date).min();
            order.needed = rows.iter().map(|(_, quantity)| *quantity).sum();
            let needs = rows.iter();
            let needs = needs.flat_map(|(need, _)| paths(&need.user, &users, &places));
            order.needs = needs.collect();
            let users = rows.iter().filter_map(|(need, _)| match &need.user {
                User::Order(id) => Some(id.clone()),
                User::Sale(_) => None,
            });
            order.users = users.collect();
        }
        find_groups(&mut orders.0);
        number_lots(&mut orders.0);
        number_lots(&mut orders.1);
        Self {
            date,
            planned: orders.0,
            released: orders.1,
            waiting,
            open_hours,
            item_order,
            sales,
            open_needs,
        }
    }
}

// MRP joins needs that are close together, plans one quantity and splits it into lots.
fn find_groups(orders: &mut [OrderView]) {
    let same = |a: &OrderView, b: &OrderView| a.place == b.place && a.split_index < b.split_index;
    for group in orders.chunk_by_mut(same) {
        let first = group.iter().filter_map(|order| order.need_date).min();
        for order in group {
            order.group_need = first;
        }
    }
}

// Orders with the same needs get numbers by receipt date, release date and quantity.
fn number_lots(orders: &mut [OrderView]) {
    let key = |order: &OrderView| (order.receipt_date, order.release_date, order.quantity);
    orders.sort_by(|a, b| (key(a), &a.id).cmp(&(key(b), &b.id)));
    let mut counts = BTreeMap::new();
    for order in orders {
        let group = (order.place.clone(), order.needs.clone());
        let count = counts.entry(group).or_insert(0);
        *count += 1;
        order.lot = *count;
    }
}

// Follows a need up to its sales. MRP refuses a cycle.
fn paths(
    user: &User,
    users: &BTreeMap<&str, Vec<(&NeedView, Decimal)>>,
    places: &BTreeMap<String, Place>,
) -> BTreeSet<String> {
    match user {
        User::Sale(name) => BTreeSet::from([name.clone()]),
        User::Order(id) => {
            let (item, site) = &places[id];
            let above = users.get(id.as_str()).into_iter().flatten();
            let above = above.flat_map(|(need, _)| paths(&need.user, users, places));
            above
                .map(|path| format!("{path} > {item}@{site}"))
                .collect()
        }
    }
}

/// What the factory did between two plans.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Progress {
    /// Identifier of the real order for each planned order that became real.
    pub released: BTreeMap<String, String>,
    /// Real orders that ended or arrived.
    pub finished: BTreeSet<String>,
}

/// Value that changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Field {
    /// Item or site of a released order.
    Item,
    /// Source of an order.
    Source,
    /// Good units.
    Quantity,
    /// Release date.
    Release,
    /// Receipt date.
    Receipt,
    /// Parts of a released order.
    Parts,
    /// Due date of a released order.
    Due,
    /// One order became several.
    Split,
    /// Several orders became one.
    Joined,
    /// The order is not there any more.
    Vanished,
    /// The order is new.
    New,
    /// Place among the waiting work.
    Priority,
}

/// Why a value changed, as far as both plans show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reason {
    /// MRP handled two items in another order, and one took the hours of the other.
    ItemOrder,
    /// The need of the order has another date.
    MovedNeed,
    /// MRP joins needs that are close together and plans all lots for the first need.
    /// This first need changed, although no need moved. For example, stock now covers the
    /// first need, and the group begins later and gets one more need at its end.
    Group,
    /// The needs are the same, but they take another number of units of the planned orders.
    Units,
    /// A need disappeared.
    VanishedNeed,
    /// A need appeared.
    NewNeed,
    /// Released work has other hours.
    OpenHours,
    /// Another planned order took the hours, and the item order explains nothing.
    OtherOrder,
    /// The planned date is over.
    NewDay,
    /// The due time of one of the two orders changed.
    DueTime,
    /// Two orders have the same due time, and one has another sort key. The key has the dates.
    SortKey,
    /// The plans do not show a reason.
    Unknown,
}

/// One difference between two runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// Date of the second run.
    pub date: NaiveDate,
    /// Item and site.
    pub place: Place,
    /// Item, site, needs and lot number.
    pub order: String,
    /// Value that changed.
    pub field: Field,
    /// Value in the first run.
    pub old: String,
    /// Value in the second run.
    pub new: String,
    /// Why it changed.
    pub reason: Reason,
    /// Reason of the order behind this change, or the same reason if there is none.
    pub root: Reason,
    /// The facts behind the reason.
    pub detail: String,
}

impl fmt::Display for Change {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            date,
            order,
            field,
            old,
            new,
            reason,
            root,
            detail,
            ..
        } = self;
        write!(
            f,
            "{date} | {order} | {field:?} | {old} | {new} | {reason:?} ({root:?}): {detail}"
        )
    }
}

/// Compares two runs. An empty answer means that the plan is the same.
pub fn changes(before: &PlanView, after: &PlanView, progress: &Progress) -> Vec<Change> {
    let mut check = Check {
        before,
        after,
        found: Vec::new(),
        partners: BTreeMap::new(),
        moves: BTreeMap::new(),
    };
    check.released(progress);
    check.planned(progress);
    check.priority();
    check.found
}

/// The reason of a change with the order that is behind it.
#[derive(Debug, Clone)]
struct Why<'a> {
    reason: Reason,
    detail: String,
    /// Order of the second run whose own change explains this one.
    link: Option<&'a str>,
}

impl<'a> Why<'a> {
    fn new(reason: Reason, detail: impl Into<String>) -> Self {
        Self {
            reason,
            detail: detail.into(),
            link: None,
        }
    }

    fn linked(reason: Reason, detail: String, order: &'a OrderView) -> Self {
        Self {
            link: Some(&order.id),
            ..Self::new(reason, detail)
        }
    }
}

type Slot = (String, NaiveDate);

struct Check<'a> {
    before: &'a PlanView,
    after: &'a PlanView,
    found: Vec<Change>,
    /// Identifier in the second run for each order of the first run.
    partners: BTreeMap<&'a str, &'a str>,
    /// Reason for the new dates of each planned order of the second run that moved.
    moves: BTreeMap<&'a str, Why<'a>>,
}

impl<'a> Check<'a> {
    fn add(&mut self, order: &OrderView, field: Field, values: (String, String), why: Why<'a>) {
        let real = self.before.released.iter().chain(&self.after.released);
        let real = real.into_iter().any(|row| row.id == order.id);
        self.found.push(Change {
            date: self.after.date,
            place: order.place.clone(),
            order: format!("{order}{}", if real { " (released)" } else { "" }),
            field,
            old: values.0,
            new: values.1,
            reason: why.reason,
            root: self.root(&why),
            detail: why.detail,
        });
    }

    // Follows the orders behind a change until one has a reason of its own.
    fn root(&self, why: &Why<'a>) -> Reason {
        let mut known = BTreeSet::new();
        let mut why = why;
        while let Some(next) = why.link.filter(|id| known.insert(*id)) {
            let Some(next) = self.moves.get(next) else {
                break;
            };
            why = next;
        }
        why.reason
    }

    fn released(&mut self, progress: &Progress) {
        let mut open: BTreeMap<&str, &OrderView> = BTreeMap::new();
        for order in &self.after.released {
            open.insert(&order.id, order);
        }
        let place = |order: &OrderView| format!("{}@{}", order.place.0, order.place.1);
        let real = self.before.released.iter().map(|order| (order, &order.id));
        let became = self.before.planned.iter();
        let became = became.filter_map(|order| Some((order, progress.released.get(&order.id)?)));
        let known: Vec<_> = real.chain(became).collect();
        for (old, id) in known {
            let Some(new) = open.remove(id.as_str()) else {
                if !progress.finished.contains(id) {
                    let why = Why::new(Reason::Unknown, "the order did not end");
                    self.add(old, Field::Vanished, (units(old), "-".to_owned()), why);
                }
                continue;
            };
            self.partners.insert(&old.id, &new.id);
            for (field, a, b) in [
                (Field::Item, place(old), place(new)),
                (Field::Source, old.source.clone(), new.source.clone()),
                (Field::Quantity, units(old), units(new)),
                (Field::Parts, parts(old), parts(new)),
                (
                    Field::Release,
                    old.release_date.to_string(),
                    new.release_date.to_string(),
                ),
                (
                    Field::Receipt,
                    old.receipt_date.to_string(),
                    new.receipt_date.to_string(),
                ),
                (Field::Due, old.due_at.to_string(), new.due_at.to_string()),
            ] {
                let early = field == Field::Release && new.order_type == OrderType::Purchase;
                if a != b && !early {
                    let why = Why::new(Reason::Unknown, "a released order must not change");
                    self.add(new, field, (a, b), why);
                }
            }
        }
        for new in open.into_values() {
            let why = Why::new(Reason::Unknown, "no planned order became this order");
            self.add(new, Field::New, ("-".to_owned(), units(new)), why);
        }
    }

    fn planned(&mut self, progress: &Progress) {
        let mut groups = BTreeMap::<&Place, (Vec<&OrderView>, Vec<&OrderView>)>::new();
        for order in &self.before.planned {
            if !progress.released.contains_key(&order.id) {
                groups.entry(&order.place).or_default().0.push(order);
            }
        }
        for order in &self.after.planned {
            groups.entry(&order.place).or_default().1.push(order);
        }
        let open = |view: &'a PlanView, place: &Place| view.open_needs.get(place);
        let groups = groups.into_iter().map(|(place, (old, new))| {
            Group::new(old, new, open(self.before, place), open(self.after, place))
        });
        let groups: Vec<_> = groups.collect();
        let pairs = groups.iter().flat_map(|group| &group.pairs);
        self.partners.extend(
            pairs
                .clone()
                .map(|(old, new)| (old.id.as_str(), new.id.as_str())),
        );
        let dates = |order: &OrderView| (order.release_date, order.receipt_date);
        let moves = pairs.filter(|(old, new)| dates(old) != dates(new));
        self.moves = moves
            .map(|(old, new)| (new.id.as_str(), self.new_dates(old, new)))
            .collect();
        for group in &groups {
            self.group(group);
        }
    }

    fn group(&mut self, group: &Group<'a>) {
        for &(old, new) in &group.pairs {
            let split: Vec<_> = group.splits(new).collect();
            let joined: Vec<_> = group.joins(old).collect();
            let all = |main: &OrderView, others: &[&OrderView]| {
                let all = std::iter::once(&main).chain(others);
                all.map(|order| units(order))
                    .collect::<Vec<_>>()
                    .join(" + ")
            };
            let field = if !joined.is_empty() {
                Some(Field::Joined)
            } else if !split.is_empty() {
                Some(Field::Split)
            } else {
                (old.quantity != new.quantity).then_some(Field::Quantity)
            };
            if let Some(field) = field {
                let value = (all(old, &joined), all(new, &split));
                let total = |main: &OrderView, others: &[&OrderView]| {
                    main.needed + others.iter().map(|order| order.needed).sum::<Decimal>()
                };
                let needed = (total(old, &joined), total(new, &split));
                self.add(old, field, value, new_quantity(old, new, needed));
            }
            let why = self.moves.get(new.id.as_str()).cloned();
            if (old.order_type, &old.source) != (new.order_type, &new.source) {
                let text = |order: &OrderView| format!("{:?} {}", order.order_type, order.source);
                let unknown = || Why::new(Reason::Unknown, "the dates are the same");
                let why = why.clone().unwrap_or_else(unknown);
                self.add(old, Field::Source, (text(old), text(new)), why);
            }
            for (field, a, b) in [
                (Field::Release, old.release_date, new.release_date),
                (Field::Receipt, old.receipt_date, new.receipt_date),
            ] {
                if let Some(why) = why.clone().filter(|_| a != b) {
                    self.add(old, field, (a.to_string(), b.to_string()), why);
                }
            }
        }
        for old in group.vanished() {
            let why = if group.is_open(old) {
                Why::new(Reason::Units, "stock or released orders cover its need now")
            } else {
                Why::new(Reason::VanishedNeed, "its need is not in the plan any more")
            };
            self.add(old, Field::Vanished, (units(old), "-".to_owned()), why);
        }
        for new in group.appeared() {
            let why = if group.was_open(new) {
                Why::new(
                    Reason::Units,
                    "stock or released orders covered its need before",
                )
            } else {
                Why::new(Reason::NewNeed, "its need was not in the plan before")
            };
            self.add(new, Field::New, ("-".to_owned(), units(new)), why);
        }
    }

    // The plans show the values, but not the calculation. So this looks for the first fact
    // that can explain the new dates.
    fn new_dates(&self, old: &'a OrderView, new: &'a OrderView) -> Why<'a> {
        if let (Some(a), Some(b)) = (old.group_need, new.group_need)
            && a != b
        {
            let link = self.moved_user(new);
            if old.need_date != new.need_date && (link.is_some() || self.sale_moved(new)) {
                let text = format!("its need moved from {a} to {b}");
                return Why {
                    link,
                    ..Why::new(Reason::MovedNeed, text)
                };
            }
            let text = format!("the first need of its group was {a} and is now {b}");
            let mut lots = self.after.planned.iter();
            let first = lots.find(|lot| {
                lot.place == new.place && lot.group_need == Some(b) && lot.need_date == Some(b)
            });
            return Why {
                link: first.and_then(|lot| self.moved_user(lot)),
                ..Why::new(Reason::Group, text)
            };
        }
        if old.release_date < self.after.date {
            let text = format!("the day {} is over", old.release_date);
            return Why::new(Reason::NewDay, text);
        }
        let lost: Vec<_> = only(&old.hours, &new.hours);
        let won: Vec<_> = only(&new.hours, &old.hours);
        if let Some(why) = self.item_order(new, &lost, &won) {
            return why;
        }
        for slot in lost.iter().chain(&won) {
            let open = |view: &PlanView| view.open_hours.get(*slot).copied().unwrap_or(0);
            let (a, b) = (open(self.before), open(self.after));
            // More hours on a lost day, or fewer on a won day.
            if a != b && (a < b) == lost.contains(slot) {
                let text = format!(
                    "released work has {} hours in place of {} on {} on {}",
                    b / 3_600,
                    a / 3_600,
                    slot.0,
                    slot.1
                );
                return Why::new(Reason::OpenHours, text);
            }
        }
        if let Some((slot, order)) = self.taker(&lost, |_| true) {
            let text = format!("{order} took {} on {}", slot.0, slot.1);
            return Why::linked(Reason::OtherOrder, text, order);
        }
        if let Some((slot, order)) = self.giver(&won, |_| true) {
            let text = format!("{order} left {} on {}", slot.0, slot.1);
            return Why {
                link: self.partners.get(order.id.as_str()).copied(),
                ..Why::new(Reason::OtherOrder, text)
            };
        }
        Why::new(Reason::Unknown, "need, item order and hours are the same")
    }

    fn sale_moved(&self, order: &OrderView) -> bool {
        let mut needs = order.needs.iter();
        needs.any(|need| {
            let dates = self.before.sales.get(need).zip(self.after.sales.get(need));
            dates.is_some_and(|(a, b)| a != b)
        })
    }

    // The product that uses this order, if its release date changed.
    fn moved_user(&self, order: &'a OrderView) -> Option<&'a str> {
        let release = |view: &PlanView, id: &str| {
            let mut rows = view.planned.iter();
            rows.find(|row| row.id == id).map(|row| row.release_date)
        };
        let moved = |id: &&String| {
            let mut partners = self.partners.iter();
            let old = partners.find(|(_, new)| **new == id.as_str());
            old.is_some_and(|(old, _)| release(self.before, old) != release(self.after, id))
        };
        order.users.iter().find(moved).map(String::as_str)
    }

    // An order that newly works on one of these days.
    fn taker<'b>(
        &self,
        slots: &[&'b Slot],
        wanted: impl Fn(&Place) -> bool,
    ) -> Option<(&'b Slot, &'a OrderView)> {
        slots.iter().find_map(|slot| {
            let has = |order: &&OrderView| order.hours.contains_key(*slot);
            let known = self.before.planned.iter().filter(has);
            let known: Vec<_> = known
                .filter_map(|order| self.partners.get(order.id.as_str()))
                .collect();
            let mut now = self.after.planned.iter().filter(has);
            now.find(|order| wanted(&order.place) && !known.contains(&&order.id.as_str()))
                .map(|order| (*slot, order))
        })
    }

    // An order of the first run that no longer works on one of these days.
    fn giver<'b>(
        &self,
        slots: &[&'b Slot],
        wanted: impl Fn(&Place) -> bool,
    ) -> Option<(&'b Slot, &'a OrderView)> {
        slots.iter().find_map(|slot| {
            let has = |order: &&OrderView| order.hours.contains_key(*slot);
            let now = self.after.planned.iter().filter(has);
            let now: Vec<_> = now.map(|order| order.id.as_str()).collect();
            let mut before = self.before.planned.iter().filter(has);
            before
                .find(|order| {
                    let partner = self.partners.get(order.id.as_str());
                    wanted(&order.place) && partner.is_none_or(|id| !now.contains(id))
                })
                .map(|order| (*slot, order))
        })
    }

    fn item_order(&self, own: &OrderView, lost: &[&Slot], won: &[&Slot]) -> Option<Why<'a>> {
        let place = &own.place;
        let rank =
            |view: &PlanView, place: &Place| view.item_order.iter().position(|row| row == place);
        let (a, b) = (rank(self.before, place)?, rank(self.after, place)?);
        // Whether MRP handled the other item before this one, in both runs.
        let sides = |other: &Place| {
            let other = rank(self.before, other).zip(rank(self.after, other));
            other.map(|(before, after)| (before < a, after < b))
        };
        let turned = |other: &Place| sides(other).is_some_and(|(before, after)| before != after);
        let taker = self.taker(lost, turned).map(|row| (row, "took"));
        let giver = || self.giver(won, turned).map(|row| (row, "left"));
        let ((slot, order), what) = taker.or_else(giver)?;
        let other = &order.place.0;
        let first = if sides(&order.place).is_some_and(|(_, after)| after) {
            "before"
        } else {
            "after"
        };
        let text = format!(
            "MRP now handles {other} {first} {}, and {other} {what} {} on {}",
            place.0, slot.0, slot.1
        );
        Some(Why::new(Reason::ItemOrder, text))
    }

    fn priority(&mut self) {
        let waiting = |view: &'a PlanView| -> Vec<&'a OrderView> {
            let orders = || view.planned.iter().chain(&view.released);
            let rows = view.waiting.iter();
            rows.filter_map(|id| orders().find(|order| order.id == *id))
                .collect()
        };
        let (before, after) = (waiting(self.before), waiting(self.after));
        // Only work that waits in both plans has a place. An equal order that left is no
        // reason for a new place of another one.
        let stays: Vec<_> = before
            .iter()
            .filter_map(|old| {
                let partner = self.partners.get(old.id.as_str())?;
                let new = after.iter().find(|order| order.id == *partner)?;
                Some((*old, *new))
            })
            .collect();
        let before: Vec<_> = stays.iter().map(|(old, _)| *old).collect();
        let mut after = after;
        after.retain(|order| stays.iter().any(|(_, new)| new.id == order.id));
        // The scheduler numbers equal orders of one item, so their place has no meaning.
        let place = |list: &[&OrderView], order: &OrderView| {
            let same = |other: &&OrderView| {
                other.place == order.place
                    && other.due_at == order.due_at
                    && values(other) == values(order)
            };
            list.iter().position(same)
        };
        let mut both: Vec<_> = stays
            .iter()
            .filter_map(|&(old, new)| Some((place(&before, old)?, place(&after, new)?, old, new)))
            .collect();
        both.sort_by_key(|(old, new, ..)| (*old, *new));
        let ranks: Vec<_> = both.iter().map(|(_, new, ..)| *new).collect();
        let kept = longest_rising(&ranks);
        let mut sorted = ranks.clone();
        sorted.sort_unstable();
        for (index, &(_, rank, old, new)) in both.iter().enumerate() {
            if kept.contains(&index) {
                continue;
            }
            let now = sorted.partition_point(|other| *other < rank);
            let of = |n: usize| format!("{} of {}", n + 1, both.len());
            let turned = both
                .iter()
                .enumerate()
                .find(|(other, (_, other_rank, ..))| {
                    kept.contains(other)
                        && *other_rank != rank
                        && (*other < index) != (*other_rank < rank)
                });
            let due = |a: &OrderView, b: &OrderView| {
                (a.due_at != b.due_at).then(|| {
                    format!(
                        "the due time of {a} moved from {} to {}",
                        a.due_at, b.due_at
                    )
                })
            };
            let why = match turned {
                Some((_, &(.., a, b))) => {
                    if let Some(text) = due(old, new) {
                        Why::linked(Reason::DueTime, text, new)
                    } else if let Some(text) = due(a, b) {
                        Why::linked(Reason::DueTime, text, b)
                    } else {
                        let text = format!("it has the due time of {a}, and a sort key changed");
                        Why::new(Reason::SortKey, text)
                    }
                }
                None => Why::new(Reason::Unknown, "no other order explains it"),
            };
            self.add(old, Field::Priority, (of(index), of(now)), why);
        }
    }
}

fn new_quantity<'a>(old: &OrderView, new: &OrderView, needed: (Decimal, Decimal)) -> Why<'a> {
    let list = |rows: Vec<&String>| {
        let rows: Vec<_> = rows.into_iter().map(String::as_str).collect();
        rows.join(", ")
    };
    let gone: Vec<_> = old.needs.difference(&new.needs).collect();
    let more: Vec<_> = new.needs.difference(&old.needs).collect();
    if !more.is_empty() {
        let text = format!("the order now also serves {}", list(more));
        Why::new(Reason::NewNeed, text)
    } else if !gone.is_empty() {
        let text = format!("the order no longer serves {}", list(gone));
        Why::new(Reason::VanishedNeed, text)
    } else if needed.0 != needed.1 {
        let text = format!("the needs took {} and now take {}", needed.0, needed.1);
        Why::new(Reason::Units, text)
    } else {
        Why::new(Reason::Unknown, "the needs are the same")
    }
}

// Days of the first list that the second one does not have.
fn only<'b>(hours: &'b Hours, other: &Hours) -> Vec<&'b Slot> {
    let days = hours.keys();
    days.filter(|slot| !other.contains_key(*slot)).collect()
}

fn units(order: &OrderView) -> String {
    order.quantity.normalize().to_string()
}

// Positions of the longest list of values that never fall, the first one of several.
fn longest_rising(values: &[usize]) -> BTreeSet<usize> {
    let mut best: Vec<(usize, Option<usize>)> = Vec::with_capacity(values.len());
    for (index, value) in values.iter().enumerate() {
        let before = (0..index).filter(|other| values[*other] <= *value);
        let before = before.max_by_key(|other| (best[*other].0, usize::MAX - other));
        best.push((before.map_or(1, |other| best[other].0 + 1), before));
    }
    let mut next = (0..values.len()).max_by_key(|index| (best[*index].0, usize::MAX - index));
    let mut kept = BTreeSet::new();
    while let Some(index) = next {
        kept.insert(index);
        next = best[index].1;
    }
    kept
}

fn parts(order: &OrderView) -> String {
    let rows = order.parts.iter();
    let rows: Vec<_> = rows
        .map(|(part, quantity)| format!("{} {part}", quantity.normalize()))
        .collect();
    rows.join(", ")
}

/// One plan with the work of the factory since the plan before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Day {
    /// The plan.
    pub view: PlanView,
    /// What happened between the plan before and this one.
    pub progress: Progress,
}

/// Compares each plan with the one before it.
pub fn all_changes(days: &[Day]) -> Vec<Change> {
    let pairs = days.array_windows();
    pairs
        .flat_map(|[before, after]| changes(&before.view, &after.view, &after.progress))
        .collect()
}

/// Counts the differences of each day by value and reason, one line for each day.
pub fn table(days: &[Day]) -> String {
    let mut text = String::from(
        "| Plan | Differences | Values | Reasons | First reasons |\n|---|---:|---|---|---|\n",
    );
    for [before, after] in days.array_windows() {
        let found = changes(&before.view, &after.view, &after.progress);
        if found.is_empty() {
            continue;
        }
        let count = |names: Vec<String>| {
            let mut counts = BTreeMap::<String, usize>::new();
            for name in names {
                *counts.entry(name).or_default() += 1;
            }
            let rows = counts.into_iter().map(|(name, n)| format!("{n} {name}"));
            rows.collect::<Vec<_>>().join(", ")
        };
        let fields = count(found.iter().map(|row| format!("{:?}", row.field)).collect());
        let reasons = count(
            found
                .iter()
                .map(|row| format!("{:?}", row.reason))
                .collect(),
        );
        let roots = count(found.iter().map(|row| format!("{:?}", row.root)).collect());
        text.push_str(&format!(
            "| {} | {} | {fields} | {reasons} | {roots} |\n",
            after.view.date,
            found.len()
        ));
    }
    text
}

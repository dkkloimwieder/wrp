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

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

use chrono::{NaiveDate, NaiveDateTime};
use mrp_core::OrderType;
use rust_decimal::Decimal;

mod pairs;
use pairs::{Group, Pair, values};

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
    ///
    /// Many orders serve the same need, so they share its text.
    pub needs: BTreeSet<Arc<str>>,
    /// Orders that use the units directly. [PlanView::new] finds them.
    pub users: BTreeSet<String>,
    /// Number among the orders of the item with the same needs. [PlanView::new] finds it.
    pub lot: usize,
}

impl fmt::Display for OrderView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let needs: Vec<_> = self.needs.iter().map(|need| &**need).collect();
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
    pub open_needs: BTreeMap<Place, BTreeSet<Arc<str>>>,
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
        let mut handled = HashSet::new();
        for need in needs {
            if handled.insert(&need.place) {
                item_order.push(need.place.clone());
            }
        }
        let sales = needs.iter().filter_map(|need| match &need.user {
            User::Sale(name) => Some((name.clone(), need.need_date)),
            User::Order(_) => None,
        });
        let sales = sales.collect();
        let mut products = HashMap::new();
        let mut places = HashMap::new();
        for order in orders.0.iter().chain(&orders.1) {
            let next = products.len();
            let number = *products.entry(&order.place).or_insert(next);
            places.insert(order.id.as_str(), (number, &order.place));
        }
        let rows: HashMap<_, _> = needs.iter().map(|need| (need.id.as_str(), need)).collect();
        let mut users = Users::new();
        for peg in pegs {
            let row = (rows[peg.need.as_str()], peg.quantity);
            users.entry(&peg.order).or_default().push(row);
        }
        let mut paths = Paths::new(&users, &places);
        let mut open_paths = HashMap::<&Place, Vec<usize>>::new();
        for need in needs {
            let row = open_paths.entry(&need.place).or_default();
            row.extend_from_slice(&paths.of_user(&need.user));
        }
        for order in orders.0.iter().chain(&orders.1) {
            paths.of_order(&order.id);
        }
        let texts = paths.finish();
        let open_needs = open_paths.into_iter();
        let open_needs = open_needs.map(|(place, mut row)| {
            row.sort_unstable();
            row.dedup();
            (place.clone(), texts.of(&row))
        });
        let open_needs = open_needs.collect();
        for order in orders.0.iter_mut().chain(&mut orders.1) {
            let rows = users.get(order.id.as_str()).map_or(&[][..], Vec::as_slice);
            order.need_date = rows.iter().map(|(need, _)| need.need_date).min();
            order.needed = rows.iter().map(|(_, quantity)| *quantity).sum();
            order.needs = texts.of(texts.numbers(&order.id));
            let users = rows.iter().filter_map(|(need, _)| match &need.user {
                User::Order(id) => Some(id.clone()),
                User::Sale(_) => None,
            });
            order.users = users.collect();
        }
        find_groups(&mut orders.0);
        number_lots(&mut orders.0, &texts);
        number_lots(&mut orders.1, &texts);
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
fn number_lots(orders: &mut [OrderView], texts: &Texts<'_>) {
    orders.sort_by_cached_key(|order| {
        let dates = (order.receipt_date, order.release_date);
        (dates, order.quantity, order.id.clone())
    });
    let mut counts = HashMap::new();
    let lots = orders.iter().map(|order| {
        let group = (&order.place, texts.numbers(&order.id));
        let count = counts.entry(group).or_insert(0);
        *count += 1;
        *count
    });
    let lots: Vec<usize> = lots.collect();
    for (order, lot) in orders.iter_mut().zip(lots) {
        order.lot = lot;
    }
}

type Places<'a> = HashMap<&'a str, (usize, &'a Place)>;
type Users<'a> = HashMap<&'a str, Vec<(&'a NeedView, Decimal)>>;

/// Finds the way of each need up to its sales. MRP refuses a cycle.
///
/// If lots share needs, the ways to a sale double at each level. So the walk reads each order
/// only once and keeps the answer.
struct Paths<'a, 'p> {
    users: &'a Users<'a>,
    /// Number and name of the product of each order.
    places: &'p Places<'p>,
    /// Text of each path, each one once. Its position is the number of the path.
    texts: Vec<Arc<str>>,
    known: HashMap<Arc<str>, usize>,
    sales: HashMap<&'a str, usize>,
    /// Number of a path with one more product at its end.
    longer: HashMap<(usize, usize), usize>,
    /// Paths of the needs that each order serves, in rising order.
    of_orders: HashMap<&'a str, Rc<[usize]>>,
    /// The same paths with the product of the order at their end.
    of_users: HashMap<&'a str, Rc<[usize]>>,
}

impl<'a, 'p> Paths<'a, 'p> {
    fn new(users: &'a Users<'a>, places: &'p Places<'p>) -> Self {
        Self {
            users,
            places,
            texts: Vec::new(),
            known: HashMap::new(),
            sales: HashMap::new(),
            longer: HashMap::new(),
            of_orders: HashMap::new(),
            of_users: HashMap::new(),
        }
    }

    fn of_user(&mut self, user: &'a User) -> Rc<[usize]> {
        match user {
            User::Sale(name) => {
                if let Some(path) = self.sales.get(name.as_str()) {
                    return Rc::new([*path]);
                }
                let path = self.number(name.as_str().into());
                self.sales.insert(name, path);
                Rc::new([path])
            }
            User::Order(id) => {
                if let Some(known) = self.of_users.get(id.as_str()) {
                    return Rc::clone(known);
                }
                let place = self.places[id.as_str()];
                let above = self.of_order(id);
                let paths = above.iter().map(|path| self.longer(*path, place));
                let paths: Rc<[usize]> = paths.collect();
                self.of_users.insert(id, Rc::clone(&paths));
                paths
            }
        }
    }

    fn of_order(&mut self, id: &str) -> Rc<[usize]> {
        if let Some(known) = self.of_orders.get(id) {
            return Rc::clone(known);
        }
        let users = self.users;
        let Some((id, rows)) = users.get_key_value(id) else {
            return Rc::default();
        };
        let mut paths = Vec::new();
        for (need, _) in rows {
            paths.extend_from_slice(&self.of_user(&need.user));
        }
        paths.sort_unstable();
        paths.dedup();
        let paths: Rc<[usize]> = paths.into();
        self.of_orders.insert(id, Rc::clone(&paths));
        paths
    }

    fn longer(&mut self, path: usize, (product, place): (usize, &Place)) -> usize {
        if let Some(known) = self.longer.get(&(path, product)) {
            return *known;
        }
        let (item, site) = place;
        let number = self.number(format!("{} > {item}@{site}", self.texts[path]).into());
        self.longer.insert((path, product), number);
        number
    }

    // Two sales with strange names can give the same text, so the text decides.
    fn number(&mut self, text: Arc<str>) -> usize {
        let next = self.texts.len();
        let number = *self.known.entry(Arc::clone(&text)).or_insert(next);
        if number == next {
            self.texts.push(text);
        }
        number
    }

    fn finish(self) -> Texts<'a> {
        Texts {
            texts: self.texts,
            of_orders: self.of_orders,
        }
    }
}

/// The paths of [Paths] as text.
struct Texts<'a> {
    texts: Vec<Arc<str>>,
    of_orders: HashMap<&'a str, Rc<[usize]>>,
}

impl Texts<'_> {
    fn of(&self, paths: &[usize]) -> BTreeSet<Arc<str>> {
        let texts = paths.iter().map(|path| Arc::clone(&self.texts[*path]));
        texts.collect()
    }

    /// Numbers of the needs that this order serves, in rising order.
    fn numbers(&self, order: &str) -> &[usize] {
        self.of_orders.get(order).map_or(&[], |paths| paths)
    }
}

/// What the factory did between two plans.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Progress {
    /// Identifier of the real order for each planned order that became real.
    pub released: BTreeMap<String, String>,
    /// Real orders that ended, arrived or were canceled.
    pub finished: BTreeSet<String>,
    /// Real orders that lost units at any time since the start.
    pub reduced: BTreeSet<String>,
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
    /// Units of the released order were lost, or units that it waited for.
    Loss,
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
    let mut check = compare(before, after, progress);
    check.priority();
    check.found
}

fn compare<'a>(before: &'a PlanView, after: &'a PlanView, progress: &'a Progress) -> Check<'a> {
    let real = before.released.iter().chain(&after.released);
    let mut check = Check {
        before: Index::new(before),
        after: Index::new(after),
        real: real.map(|order| order.id.as_str()).collect(),
        found: Vec::new(),
        partners: HashMap::new(),
        old_partners: HashMap::new(),
        moves: BTreeMap::new(),
    };
    check.released(progress);
    check.planned(progress);
    check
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

/// A plan with the ways to its rows. [changes] asks for the same rows many times.
struct Index<'a> {
    view: &'a PlanView,
    planned: HashMap<&'a str, &'a OrderView>,
    /// The rows that explain new dates. Most plans have none, so the first question fills them.
    facts: OnceCell<Facts<'a>>,
}

struct Facts<'a> {
    /// Planned orders with hours on a day, in the order of the plan.
    slots: HashMap<&'a Slot, Vec<&'a OrderView>>,
    /// Position of each item in the order in which MRP handled them.
    ranks: HashMap<&'a Place, usize>,
    /// First lot of each group whose own need is the first need of the group.
    group_heads: HashMap<(&'a Place, NaiveDate), &'a OrderView>,
}

impl<'a> Facts<'a> {
    fn new(view: &'a PlanView) -> Self {
        let mut slots = HashMap::<_, Vec<_>>::new();
        let mut group_heads = HashMap::new();
        for order in &view.planned {
            for slot in order.hours.keys() {
                slots.entry(slot).or_default().push(order);
            }
            if let Some(date) = order.need_date
                && order.group_need == Some(date)
            {
                group_heads.entry((&order.place, date)).or_insert(order);
            }
        }
        let mut ranks = HashMap::new();
        for (rank, place) in view.item_order.iter().enumerate() {
            ranks.entry(place).or_insert(rank);
        }
        Self {
            slots,
            ranks,
            group_heads,
        }
    }
}

impl<'a> Index<'a> {
    fn new(view: &'a PlanView) -> Self {
        let mut planned = HashMap::with_capacity(view.planned.len());
        for order in &view.planned {
            planned.entry(order.id.as_str()).or_insert(order);
        }
        Self {
            view,
            planned,
            facts: OnceCell::new(),
        }
    }

    fn facts(&self) -> &Facts<'a> {
        self.facts.get_or_init(|| Facts::new(self.view))
    }

    fn at(&self, slot: &Slot) -> &[&'a OrderView] {
        self.facts().slots.get(slot).map_or(&[], Vec::as_slice)
    }

    fn rank(&self, place: &Place) -> Option<usize> {
        self.facts().ranks.get(place).copied()
    }

    fn release(&self, id: &str) -> Option<NaiveDate> {
        self.planned.get(id).map(|order| order.release_date)
    }

    /// Whether a planned order has hours on this day.
    fn works(&self, id: &str, slot: &Slot) -> bool {
        let order = self.planned.get(id);
        order.is_some_and(|order| order.hours.contains_key(slot))
    }

    /// The waiting work in its order. A planned order comes before a real one with its number.
    fn waiting(&self) -> Vec<&'a OrderView> {
        let mut real = BTreeMap::new();
        for order in &self.view.released {
            real.entry(order.id.as_str()).or_insert(order);
        }
        let find = |id: &String| self.planned.get(id.as_str()).or(real.get(id.as_str()));
        let rows = self.view.waiting.iter();
        rows.filter_map(|id| find(id).copied()).collect()
    }
}

struct Check<'a> {
    before: Index<'a>,
    after: Index<'a>,
    /// Identifiers of the real orders of both runs.
    real: HashSet<&'a str>,
    found: Vec<Change>,
    /// Identifier in the second run for each order of the first run.
    partners: HashMap<&'a str, &'a str>,
    /// Identifier in the first run for each order of the second run.
    old_partners: HashMap<&'a str, &'a str>,
    /// Reason for the new dates of each planned order of the second run that moved.
    moves: BTreeMap<&'a str, Why<'a>>,
}

impl<'a> Check<'a> {
    fn add(&mut self, order: &OrderView, field: Field, values: (String, String), why: Why<'a>) {
        let real = self.real.contains(order.id.as_str());
        self.found.push(Change {
            date: self.after.view.date,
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
        for order in &self.after.view.released {
            open.insert(&order.id, order);
        }
        let before = self.before.view;
        let real = before.released.iter().map(|order| (order, &order.id));
        let became = before.planned.iter();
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
            for (field, a, b) in released_changes(old, new) {
                let early = field == Field::Release && new.order_type == OrderType::Purchase;
                if a != b && !early {
                    let why = if progress.reduced.contains(id) && is_smaller(field, old, new) {
                        Why::new(Reason::Loss, "units of the order or below it were lost")
                    } else {
                        Why::new(Reason::Unknown, "a released order must not change")
                    };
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
        let mut groups = HashMap::<&Place, (Vec<&OrderView>, Vec<&OrderView>)>::new();
        let (before, after) = (self.before.view, self.after.view);
        for order in &before.planned {
            if !progress.released.contains_key(&order.id) {
                groups.entry(&order.place).or_default().0.push(order);
            }
        }
        for order in &after.planned {
            groups.entry(&order.place).or_default().1.push(order);
        }
        let open = |view: &'a PlanView, place: &Place| view.open_needs.get(place);
        let mut groups: Vec<_> = groups.into_iter().collect();
        groups.sort_unstable_by_key(|(place, _)| *place);
        let groups = groups.into_iter().map(|(place, (old, new))| {
            Group::new(old, new, open(before, place), open(after, place))
        });
        let groups: Vec<_> = groups.collect();
        let pairs = groups.iter().flat_map(|group| &group.pairs);
        let ids = pairs
            .clone()
            .map(|pair| (pair.old.id.as_str(), pair.new.id.as_str()));
        self.partners.extend(ids);
        let old = self.partners.iter().map(|(old, new)| (*new, *old));
        self.old_partners = old.collect();
        let dates = |order: &OrderView| (order.release_date, order.receipt_date);
        let moves = pairs.filter(|pair| dates(pair.old) != dates(pair.new));
        self.moves = moves
            .map(|pair| (pair.new.id.as_str(), self.new_dates(pair.old, pair.new)))
            .collect();
        for group in &groups {
            self.group(group);
        }
    }

    fn group(&mut self, group: &Group<'a>) {
        for Pair {
            old,
            new,
            split,
            joined,
        } in &group.pairs
        {
            let (old, new) = (*old, *new);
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
                let value = (all(old, joined), all(new, split));
                let total = |main: &OrderView, others: &[&OrderView]| {
                    main.needed + others.iter().map(|order| order.needed).sum::<Decimal>()
                };
                let needed = (total(old, joined), total(new, split));
                self.add(old, field, value, new_quantity(old, new, needed, field));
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
        for &(old, is_open) in &group.vanished {
            let why = if is_open {
                Why::new(Reason::Units, "stock or released orders cover its need now")
            } else {
                Why::new(Reason::VanishedNeed, "its need is not in the plan any more")
            };
            self.add(old, Field::Vanished, (units(old), "-".to_owned()), why);
        }
        for &(new, was_open) in &group.appeared {
            let why = if was_open {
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
            let first = self.after.facts().group_heads.get(&(&new.place, b));
            return Why {
                link: first.and_then(|lot| self.moved_user(lot)),
                ..Why::new(Reason::Group, text)
            };
        }
        if old.release_date < self.after.view.date {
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
            let (a, b) = (open(self.before.view), open(self.after.view));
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
        if let Some(why) = self.other_seconds(old, new) {
            return why;
        }
        Why::new(Reason::Unknown, "need, item order and hours are the same")
    }

    // The days of all orders can stay the same, but one order can take more seconds of a
    // shared day. The other one then needs a day more or a day less.
    fn other_seconds(&self, old: &OrderView, new: &'a OrderView) -> Option<Why<'a>> {
        let seconds = |order: &OrderView, slot: &Slot| order.hours.get(slot).copied().unwrap_or(0);
        let slots: BTreeSet<&Slot> = old.hours.keys().chain(new.hours.keys()).collect();
        for slot in slots {
            // The seconds that this order lost here went to somebody else, or the other way.
            let own = seconds(new, slot) - seconds(old, slot);
            let gave = |a: i64, b: i64| (own < 0 && b > a) || (own > 0 && b < a);
            let open = |view: &PlanView| view.open_hours.get(slot).copied().unwrap_or(0);
            let (a, b) = (open(self.before.view), open(self.after.view));
            if gave(a, b) {
                let text = minutes("released work", (a, b), slot);
                return Some(Why::new(Reason::OpenHours, text));
            }
            for order in self.after.at(slot) {
                let partner = self.old_partners.get(order.id.as_str());
                let partner = partner.and_then(|id| self.before.planned.get(id));
                let a = partner.map_or(0, |order| seconds(order, slot));
                let b = seconds(order, slot);
                if order.id != new.id && gave(a, b) {
                    let text = minutes(order, (a, b), slot);
                    return Some(Why::linked(Reason::OtherOrder, text, order));
                }
            }
            // A lot can gain seconds on a day it already shared with an
            // order that no longer works there. The second plan cannot name it.
            if own > 0
                && let Some((_, order)) = self.giver(&[slot], |_| true)
            {
                let text = minutes(order, (seconds(order, slot), 0), slot);
                return Some(Why {
                    link: self.partners.get(order.id.as_str()).copied(),
                    ..Why::new(Reason::OtherOrder, text)
                });
            }
        }
        None
    }

    fn sale_moved(&self, order: &OrderView) -> bool {
        let mut needs = order.needs.iter();
        needs.any(|need| {
            let (before, after) = (self.before.view, self.after.view);
            let dates = before.sales.get(&**need).zip(after.sales.get(&**need));
            dates.is_some_and(|(a, b)| a != b)
        })
    }

    // The product that uses this order, if its release date changed.
    fn moved_user(&self, order: &'a OrderView) -> Option<&'a str> {
        let moved = |id: &&String| {
            let old = self.old_partners.get(id.as_str());
            old.is_some_and(|old| self.before.release(old) != self.after.release(id))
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
            let known = |order: &OrderView| {
                let old = self.old_partners.get(order.id.as_str());
                old.is_some_and(|old| self.before.works(old, slot))
            };
            let mut now = self.after.at(slot).iter();
            now.find(|order| wanted(&order.place) && !known(order))
                .map(|order| (*slot, *order))
        })
    }

    // An order of the first run that no longer works on one of these days.
    fn giver<'b>(
        &self,
        slots: &[&'b Slot],
        wanted: impl Fn(&Place) -> bool,
    ) -> Option<(&'b Slot, &'a OrderView)> {
        slots.iter().find_map(|slot| {
            let mut before = self.before.at(slot).iter();
            before
                .find(|order| {
                    let partner = self.partners.get(order.id.as_str());
                    wanted(&order.place) && partner.is_none_or(|id| !self.after.works(id, slot))
                })
                .map(|order| (*slot, *order))
        })
    }

    fn item_order(&self, own: &OrderView, lost: &[&Slot], won: &[&Slot]) -> Option<Why<'a>> {
        let place = &own.place;
        let (a, b) = (self.before.rank(place)?, self.after.rank(place)?);
        // Whether MRP handled the other item before this one, in both runs.
        let sides = |other: &Place| {
            let other = self.before.rank(other).zip(self.after.rank(other));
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
        let (before, after) = (self.before.waiting(), self.after.waiting());
        let ids: BTreeMap<_, _> = after.iter().map(|row| (row.id.as_str(), *row)).collect();
        // Only work that waits in both plans has a place. An equal order that left is no
        // reason for a new place of another one.
        let stays: Vec<_> = before
            .iter()
            .filter_map(|old| {
                let partner = self.partners.get(old.id.as_str())?;
                let new = ids.get(partner)?;
                Some((*old, *new))
            })
            .collect();
        let before: Vec<_> = stays.iter().map(|(old, _)| *old).collect();
        let mut after = after;
        let ids: BTreeSet<_> = stays.iter().map(|(_, new)| new.id.as_str()).collect();
        after.retain(|order| ids.contains(order.id.as_str()));
        // The scheduler numbers equal orders of one item, so their place has no meaning.
        let key = |order: &'a OrderView| (&order.place, order.due_at, values(order));
        let places = |list: &[&'a OrderView]| {
            let mut places = BTreeMap::new();
            for (place, order) in list.iter().enumerate() {
                places.entry(key(order)).or_insert(place);
            }
            places
        };
        let (olds, news) = (places(&before), places(&after));
        let mut both: Vec<_> = stays
            .iter()
            .filter_map(|&(old, new)| {
                let places = (*olds.get(&key(old))?, *news.get(&key(new))?);
                Some((places.0, places.1, old, new))
            })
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

// Whether an order only has fewer units or fewer parts than before.
fn is_smaller(field: Field, old: &OrderView, new: &OrderView) -> bool {
    match field {
        Field::Quantity => new.quantity < old.quantity,
        Field::Parts => {
            let units = |part| old.parts.get(part).copied().unwrap_or_default();
            new.parts
                .iter()
                .all(|(part, number)| *number <= units(part))
        }
        _ => false,
    }
}

fn new_quantity<'a>(
    old: &OrderView,
    new: &OrderView,
    needed: (Decimal, Decimal),
    field: Field,
) -> Why<'a> {
    let list = |rows: Vec<&Arc<str>>| {
        let rows: Vec<_> = rows.into_iter().map(|need| &**need).collect();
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
    } else if matches!(field, Field::Split | Field::Joined)
        && let (Some(a), Some(b)) = (old.group_need, new.group_need)
        && a != b
    {
        Why::new(
            Reason::Group,
            format!("the first need of its group was {a} and is now {b}"),
        )
    } else {
        Why::new(Reason::Unknown, "the needs are the same")
    }
}

// Days of the first list that the second one does not have.
fn only<'b>(hours: &'b Hours, other: &Hours) -> Vec<&'b Slot> {
    let days = hours.keys();
    days.filter(|slot| !other.contains_key(*slot)).collect()
}

fn minutes(who: impl fmt::Display, (old, new): (i64, i64), slot: &Slot) -> String {
    format!(
        "{who} has {} minutes in place of {} on {} on {}",
        new / 60,
        old / 60,
        slot.0,
        slot.1
    )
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

// The values of a released order that differ, as text. The caller compares the texts too,
// because two different lists of parts can look the same. Most orders keep all values, so
// this makes no text for them.
fn released_changes(old: &OrderView, new: &OrderView) -> Vec<(Field, String, String)> {
    let mut found = Vec::new();
    let mut check = |field, is_equal: bool, text: fn(&OrderView) -> String| {
        if !is_equal {
            found.push((field, text(old), text(new)));
        }
    };
    check(Field::Item, old.place == new.place, |order| {
        format!("{}@{}", order.place.0, order.place.1)
    });
    check(Field::Source, old.source == new.source, |order| {
        order.source.clone()
    });
    check(Field::Quantity, old.quantity == new.quantity, units);
    check(Field::Parts, old.parts == new.parts, parts);
    let release = old.release_date == new.release_date;
    check(Field::Release, release, |order| {
        order.release_date.to_string()
    });
    let receipt = old.receipt_date == new.receipt_date;
    check(Field::Receipt, receipt, |order| {
        order.receipt_date.to_string()
    });
    check(Field::Due, old.due_at == new.due_at, |order| {
        format!("{} for {:?}", order.due_at, order.needs)
    });
    found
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

/// Compares plans with an exact check of the order of waiting jobs across release.
///
/// A new work order number replaces the planned key. It may reverse a tie
/// with another job, but cannot reorder two jobs that were already real.
/// A preview still waiting for release has no work number in either plan.
/// Every changed due time is reported with both sets of pegged needs so
/// a test must name the reassignment before accepting a change.
pub fn release_changes(days: &[Day]) -> Vec<Change> {
    let mut changes = Vec::new();
    for [before, after] in days.array_windows() {
        let progress = &after.progress;
        let mut check = compare(&before.view, &after.view, progress);
        let waiting = check.after.waiting();
        let ranks: BTreeMap<_, _> = waiting
            .iter()
            .filter(|row| check.real.contains(row.id.as_str()))
            .enumerate()
            .map(|(i, row)| (row.id.as_str(), (i, *row)))
            .collect();
        let pairs: Vec<_> = check
            .before
            .waiting()
            .into_iter()
            .filter_map(|old| {
                let released = progress.released.get(&old.id);
                let id = released.unwrap_or(&old.id);
                let &(rank, new) = ranks.get(id.as_str())?;
                Some((old, new, rank, released.is_some()))
            })
            .collect();
        for (i, &(a, b, rank, new_job)) in pairs.iter().enumerate() {
            for &(c, d, other, other_new) in &pairs[i + 1..] {
                if rank < other {
                    continue;
                }
                if (new_job || other_new) && a.due_at == c.due_at && b.due_at == d.due_at {
                    continue;
                }
                let detail = format!(
                    "{} -> {} ({}, {}) crossed {} -> {} ({}, {})",
                    a.id, b.id, a.due_at, b.due_at, c.id, d.id, c.due_at, d.due_at
                );
                check.add(
                    b,
                    Field::Priority,
                    (
                        format!("{} before {}", a.id, c.id),
                        format!("{} before {}", d.id, b.id),
                    ),
                    Why::new(Reason::SortKey, detail),
                );
            }
        }
        changes.extend(check.found);
    }
    changes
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

//! A factory that follows the plan of each day and remembers what a plan needs.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Datelike, Days, NaiveDate};
use mrp_core::fixture::day;
use mrp_core::{
    ActionTarget, ActionType, CompactPlanningResult, DemandOccurrence, DemandRef, EarlyPart,
    EnabledSupply, ExtKey, LotGroupId, LotOrigin, LotSizingRule, OpenPart, OpeningStock, OrderType,
    PastGroup, PastOrder, PlanHistory, PlannedOrder, PlanningMethod, PlanningSnapshot, PoolNodeKey,
    ReleasedOperation, SupplyOccurrence, SupplyRef, SupplyType, TriggerType, plan_compact,
};
use rust_decimal::Decimal;

use super::plant::{Random, key};

/// How the work and the deliveries differ from the plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Plan,
    Early,
    Late,
    Scrap,
}

/// One way to run the factory.
#[derive(Clone, Copy, Debug)]
pub struct Case {
    pub mode: Mode,
    /// Days between two plans, and days before its release on which work becomes real.
    pub replan: i32,
    pub release: i32,
    /// Days that the plan sees, or all sales from the start.
    pub horizon: Option<i32>,
    pub capacity: bool,
    /// Whether a plan gets the values of the simulation, or only what a database stores.
    pub history: bool,
    pub days: i32,
}

/// One part of a lot with the BOM lines from the lot to the part.
#[derive(Clone, Debug)]
struct Part {
    node: PoolNodeKey,
    quantity: Decimal,
    line_path: Vec<String>,
}

/// Work center, seconds of the operation and its booked days.
type Booked = (ExtKey, i64, BTreeMap<NaiveDate, i64>);

#[derive(Clone, Debug)]
pub struct Lot {
    pub order: PlannedOrder,
    pub origin: LotOrigin,
    pub group: LotGroupId,
    pub need: Option<NaiveDate>,
    /// Day of a refill that waits for hours, from its message.
    refill: Option<NaiveDate>,
    pub late: bool,
    pub pegs: Vec<String>,
    parts: Vec<Part>,
    booked: Vec<Booked>,
}

struct Real {
    id: String,
    lot: Lot,
    started: Option<NaiveDate>,
    done: Option<NaiveDate>,
    arrived: bool,
    slip: u64,
    good: Decimal,
}

#[derive(Default, Debug)]
pub struct Outcome {
    pub changed: usize,
    pub compared: usize,
    pub on_time: usize,
    pub sales: usize,
    pub late_days: i64,
    pub late_lots: usize,
    pub lots: usize,
    /// Units of all orders and of the last plan.
    pub units: Decimal,
    pub first: Option<String>,
}

type Values = (PoolNodeKey, ExtKey, Decimal, NaiveDate, NaiveDate);

fn values(lot: &Lot) -> Values {
    let order = &lot.order;
    (
        order.node.clone(),
        order.item_source_id.clone(),
        order.quantity.normalize(),
        order.release_date,
        order.receipt_date,
    )
}

fn after(date: NaiveDate, days: u64) -> NaiveDate {
    date + Days::new(days)
}

/// Reads all lots of a plan and checks what must hold in every plan.
pub fn lots(snapshot: &PlanningSnapshot, result: &CompactPlanningResult<'_>) -> Vec<Lot> {
    let known: BTreeSet<_> = snapshot.demands.iter().map(|row| &row.demand).collect();
    let lines: BTreeMap<_, _> = snapshot
        .boms
        .iter()
        .flat_map(|bom| &bom.components)
        .map(|line| (&line.bom_operation_line_id, line.durable_key.as_str()))
        .collect();
    let phantoms: BTreeSet<_> = snapshot
        .policies
        .iter()
        .filter(|policy| policy.phantom)
        .map(|policy| &policy.item_id)
        .collect();
    let mut parts = BTreeMap::<_, Vec<Part>>::new();
    for row in result.requirements() {
        let Some(EnabledSupply::PlannedOrder(id)) = row.enables_supply.as_deref() else {
            assert!(
                known.contains(row.demand.as_ref()),
                "{:?} is not real",
                row.demand
            );
            continue;
        };
        if phantoms.contains(&row.node.item_id) {
            continue;
        }
        let mut line_path = Vec::new();
        let (mut line, mut parent) = (row.bom_operation_line_id, row.parent_requirement_id);
        loop {
            line_path.extend(line.map(|id| lines[id].to_owned()));
            let Some(id) = parent else { break };
            let above = result.requirement_at(usize::try_from(id.0).unwrap() - 1);
            (line, parent) = (above.bom_operation_line_id, above.parent_requirement_id);
        }
        line_path.reverse();
        parts.entry(*id).or_default().push(Part {
            node: row.node.clone(),
            quantity: row.required_qty,
            line_path,
        });
    }
    let mut pegs = BTreeMap::<_, Vec<String>>::new();
    for peg in result.peggings() {
        if let SupplyRef::Planned(id) = *peg.supply {
            let row = result.requirement_at(usize::try_from(peg.requirement_id.0).unwrap() - 1);
            let text = format!("{:?} {} on {}", row.demand, peg.pegged_qty, row.need_date);
            pegs.entry(id).or_default().push(text);
        }
    }
    let mut booked = BTreeMap::<_, BTreeMap<_, BTreeMap<_, _>>>::new();
    for load in result.planned_order_loads() {
        booked
            .entry(load.planned_order_id)
            .or_default()
            .entry(&load.bom_operation_id)
            .or_default()
            .insert(load.load_date, load.load_s);
    }
    if let Some(input) = &snapshot.capacity {
        for load in result.capacity_loads() {
            let limit = load.capacity_s.max(load.existing_s);
            assert!(load.load_s <= limit, "{load:?} is above the limit");
        }
        assert!(input.past_open_s.values().all(|seconds| *seconds > 0));
    }
    let needs = result.first_needs();
    let waits: BTreeMap<_, _> = result
        .actions()
        .iter()
        .filter(|row| row.action_type == ActionType::CapacityDelay)
        .filter_map(|row| match row.target {
            ActionTarget::PlannedOrder(id) => Some((id, row.suggested_date?)),
            _ => None,
        })
        .collect();
    // Other work moves a lot only to an earlier day. Only a reorder lot searches
    // forward, because it has no need date.
    let reorders = snapshot
        .policies
        .iter()
        .any(|policy| policy.planning_method == PlanningMethod::Rop);
    let dated = snapshot.capacity.is_some() && !reorders;
    if !reorders {
        // Early goods and early parts leave no need without its units.
        for row in result.requirements() {
            assert_eq!(row.uncovered_qty, Decimal::ZERO, "{row:?}");
        }
    }
    result
        .planned_orders()
        .map(|view| {
            let id = view.id;
            let origin = result.lot_origin(id).unwrap().clone();
            let days = booked.remove(&id);
            let route = snapshot
                .capacity
                .as_ref()
                .and_then(|input| view.bom_revision_id.and_then(|id| input.routes.get(id)));
            let late = route.is_some() && days.is_none();
            if dated && !late {
                assert!(
                    view.release_date <= origin.plan_release,
                    "{view:?} {origin:?}"
                );
            }
            let refill = view.trigger_type == TriggerType::SafetyStockRefill;
            let refill = waits.get(&id).copied().filter(|_| refill);
            let mut days = days.unwrap_or_default();
            let booked = route.into_iter().flatten().map(|op| {
                let seconds = op.required_s(view.start_qty).unwrap();
                let days = days.remove(&op.bom_operation_id).unwrap_or_default();
                (op.work_center_id.clone(), seconds, days)
            });
            Lot {
                booked: booked.collect(),
                order: view.into(),
                origin,
                group: result.lot_group_id(id).unwrap(),
                need: needs.get(&id).copied(),
                refill,
                late,
                pegs: pegs.remove(&id).unwrap_or_default(),
                parts: parts.remove(&id).unwrap_or_default(),
            }
        })
        .collect()
}

pub fn run(seed: u64, base: &PlanningSnapshot, case: Case, verbose: bool) -> Outcome {
    let mode = case.mode;
    let mut g = Random(seed + 991);
    let stock = base.opening_stock.iter();
    let mut stock: BTreeMap<_, _> = stock.map(|row| (row.node.clone(), row.free_qty)).collect();
    let mut sales = base.demands.clone();
    let mut orders = Vec::<Real>::new();
    let mut previous = None::<Vec<Lot>>;
    let mut out = Outcome {
        sales: sales.len(),
        ..Outcome::default()
    };
    for d in 0..case.days {
        let today = day(d);
        for order in &mut orders {
            let end = match order.lot.order.order_type {
                OrderType::Purchase => Some(after(order.lot.order.available_date, order.slip)),
                _ => order.done,
            };
            if !order.arrived && end.is_some_and(|end| end <= today) {
                *stock.entry(order.lot.order.node.clone()).or_default() += order.good;
                order.arrived = true;
            }
        }
        if d % case.replan == 0 {
            let snapshot = view(base, &stock, &sales, &orders, today, case);
            let result = plan_compact(&snapshot).unwrap_or_else(|e| {
                unreachable!("each day of a plant must have a plan, seed {seed} day {d}: {e}")
            });
            let lots = lots(&snapshot, &result);
            if d % 10 == 3 {
                assert_same_in_another_order(snapshot.clone(), &result);
            }
            if let Some(before) = &previous {
                out.compared += before.len();
                let changed = changes(before, &lots, mode);
                if !changed.is_empty() && out.first.is_none() {
                    let rows: Vec<_> = changed.iter().take(8).cloned().collect();
                    let count = changed.len();
                    let rows = rows.join("\n  ");
                    out.first = Some(format!(
                        "seed {seed} day {d} {today}: {count} rows\n  {rows}"
                    ));
                    if verbose {
                        show(before, &lots, &orders, &stock);
                    }
                }
                out.changed += changed.len();
            }
            if d == 0 {
                out.lots = lots.len();
                out.late_lots = lots.iter().filter(|lot| lot.late).count();
            }
            previous = Some(release(lots, &mut orders, d, base, case, &mut g));
        }
        ship(&mut sales, &mut stock, today, &mut out);
        work(&mut orders, &mut stock, today, mode, &mut g);
    }
    let planned = previous.iter().flatten();
    let made = orders.iter().map(|real| &real.lot);
    out.units = made.chain(planned).map(|lot| lot.order.quantity).sum();
    out
}

/// The order of the input rows must not change the plan.
fn assert_same_in_another_order(mut s: PlanningSnapshot, expected: &CompactPlanningResult<'_>) {
    s.policies.reverse();
    s.sources.reverse();
    s.boms.reverse();
    s.opening_stock.reverse();
    s.supplies.reverse();
    s.demands.reverse();
    let history = s.history.as_mut().unwrap();
    history.orders.reverse();
    history.groups.reverse();
    for order in &mut history.orders {
        order.open_parts.reverse();
        order.early_parts.reverse();
    }
    if let Some(input) = &mut s.capacity {
        input.stored_operations.reverse();
    }
    let result = plan_compact(&s).unwrap();
    let text = |result| serde_json::to_string(result).unwrap();
    assert_eq!(text(&result), text(expected));
    for order in result.planned_orders() {
        assert_eq!(result.lot_origin(order.id), expected.lot_origin(order.id));
        assert_eq!(
            result.lot_group_id(order.id),
            expected.lot_group_id(order.id)
        );
    }
}

fn changes(before: &[Lot], lots: &[Lot], mode: Mode) -> Vec<String> {
    let mut old = BTreeMap::<Values, i32>::new();
    for lot in before {
        *old.entry(values(lot)).or_default() += 1;
    }
    for lot in lots {
        *old.entry(values(lot)).or_default() -= 1;
    }
    let text = |(key, count): (&Values, &i32)| {
        let name = if *count > 0 { "old" } else { "new" };
        let (node, _, quantity, release, receipt) = key;
        let (item, site) = (&node.item_id.0, &node.site_location_id.0);
        format!("{name} {item} {site} x{quantity} {release}..{receipt} {count}")
    };
    let gone = old.iter().filter(|(_, count)| **count > 0).map(text);
    let new = old.iter().filter(|(_, count)| **count < 0).map(text);
    let (gone, new): (Vec<_>, Vec<_>) = (gone.collect(), new.collect());
    // After scrap, new lots are right. Only a changed or missing old lot counts.
    if mode == Mode::Scrap && gone.is_empty() {
        return Vec::new();
    }
    gone.into_iter().chain(new).collect()
}

fn show(before: &[Lot], lots: &[Lot], orders: &[Real], stock: &BTreeMap<PoolNodeKey, Decimal>) {
    for (name, lots) in [("OLD", before), ("NEW", lots)] {
        for lot in lots {
            let (order, origin) = (&lot.order, &lot.origin);
            eprintln!(
                "{name} {} #{} {:?} q{} plan {}..{} group {} end {:?} n{} need {:?} real {}..{} late {} pegs {:?}",
                order.node.item_id.0,
                order.id.0,
                order.trigger_type,
                order.quantity,
                origin.plan_release,
                origin.plan_date,
                origin.group.first_day,
                origin.group.end,
                origin.number,
                lot.need,
                order.release_date,
                order.receipt_date,
                lot.late,
                lot.pegs
            );
        }
    }
    for real in orders {
        let (order, origin) = (&real.lot.order, &real.lot.origin);
        eprintln!(
            "REAL {} {} {:?} q{} plan {}..{} group {} n{} real {}..{} started {:?} done {:?} arrived {}",
            real.id,
            order.node.item_id.0,
            order.trigger_type,
            real.good,
            origin.plan_release,
            origin.plan_date,
            origin.group.first_day,
            origin.number,
            order.release_date,
            order.available_date,
            real.started,
            real.done,
            real.arrived
        );
    }
    let stock = stock.iter().filter(|(_, quantity)| !quantity.is_zero());
    let stock: Vec<_> = stock
        .map(|(node, quantity)| (&node.item_id.0, quantity))
        .collect();
    eprintln!("STOCK {stock:?}");
}

/// Makes the lots of the window and the rest of their groups real. Returns the others.
fn release(
    lots: Vec<Lot>,
    orders: &mut Vec<Real>,
    d: i32,
    base: &PlanningSnapshot,
    case: Case,
    g: &mut Random,
) -> Vec<Lot> {
    // An order becomes real before the time fence can move it.
    let fence = i32::try_from(base.policies[0].planning_time_fence_days).unwrap();
    let real = |lot: &Lot| {
        let days = if lot.order.order_type == OrderType::Work {
            case.release.max(case.replan + fence)
        } else {
            case.replan + fence
        };
        lot.order.release_date < day(d + days)
    };
    let groups: BTreeSet<_> = lots
        .iter()
        .filter(|lot| real(lot))
        .map(|lot| lot.group)
        .collect();
    let (released, rest): (Vec<_>, Vec<_>) = lots
        .into_iter()
        .partition(|lot| groups.contains(&lot.group));
    for lot in released {
        let slips = case.mode == Mode::Late && g.take(5) == 0;
        let slip = if slips { 1 + g.take(3) } else { 0 };
        let scrap = case.mode == Mode::Scrap
            && lot.order.order_type == OrderType::Work
            && lot.order.quantity > Decimal::TWO
            && g.take(8) == 0;
        orders.push(Real {
            id: format!("J{:05}", orders.len() + 1),
            good: lot.order.quantity - Decimal::from(u8::from(scrap)),
            slip: u64::try_from(slip).unwrap(),
            started: None,
            done: None,
            arrived: false,
            lot,
        });
    }
    rest
}

fn ship(
    sales: &mut Vec<DemandOccurrence>,
    stock: &mut BTreeMap<PoolNodeKey, Decimal>,
    today: NaiveDate,
    out: &mut Outcome,
) {
    sales.retain(|sale| {
        let have = stock.entry(sale.node.clone()).or_default();
        if sale.need_date > today || *have < sale.quantity {
            return true;
        }
        *have -= sale.quantity;
        out.on_time += usize::from(sale.need_date == today);
        out.late_days += (today - sale.need_date).num_days();
        false
    });
}

fn work(
    orders: &mut [Real],
    stock: &mut BTreeMap<PoolNodeKey, Decimal>,
    today: NaiveDate,
    mode: Mode,
    g: &mut Random,
) {
    if today.weekday().num_days_from_monday() > 4 {
        return;
    }
    let mut waiting: Vec<_> = orders
        .iter_mut()
        .filter(|o| o.started.is_none() && o.lot.order.order_type != OrderType::Purchase)
        .collect();
    waiting.sort_by_key(|o| (o.lot.need, o.id.clone()));
    for real in waiting {
        let order = &real.lot.order;
        let work = order.order_type == OrderType::Work;
        if !(mode == Mode::Early && work) && order.release_date > today {
            continue;
        }
        let parts = &real.lot.parts;
        // One part can have several lines.
        let mut wanted = BTreeMap::<_, Decimal>::new();
        for part in parts {
            *wanted.entry(&part.node).or_default() += part.quantity;
        }
        let missing = |(node, quantity): (&&PoolNodeKey, &Decimal)| {
            stock.get(*node).copied().unwrap_or_default() < *quantity
        };
        if wanted.iter().any(missing) {
            continue;
        }
        for (node, quantity) in wanted {
            *stock.get_mut(node).unwrap() -= quantity;
        }
        let span = (order.available_date - order.release_date)
            .num_days()
            .max(1);
        let span = u64::try_from(span).unwrap();
        let span = if mode == Mode::Early && work {
            1 + u64::try_from(g.take(u32::try_from(span).unwrap())).unwrap()
        } else {
            span + real.slip
        };
        real.started = Some(today);
        real.done = Some(after(today, span));
    }
}

/// Writes the input of the plan, as the simulation does.
fn view(
    base: &PlanningSnapshot,
    stock: &BTreeMap<PoolNodeKey, Decimal>,
    sales: &[DemandOccurrence],
    orders: &[Real],
    today: NaiveDate,
    case: Case,
) -> PlanningSnapshot {
    let mut s = base.clone();
    s.snapshot_date = today;
    s.demands = sales.to_vec();
    if let Some(days) = case.horizon {
        let last = after(today, u64::try_from(days).unwrap());
        s.demands.retain(|row| row.need_date <= last);
    }
    s.opening_stock = stock
        .iter()
        .filter(|(_, quantity)| !quantity.is_zero())
        .map(|(node, quantity)| OpeningStock {
            node: node.clone(),
            free_qty: *quantity,
            expiring: BTreeMap::new(),
            hard_inventory: BTreeMap::new(),
        })
        .collect();
    if !case.capacity {
        s.capacity = None;
    }
    let mut history = PlanHistory::default();
    for real in orders {
        let (order, origin) = (&real.lot.order, &real.lot.origin);
        let policy = base.policies.iter().find(|p| {
            p.item_id == order.node.item_id && p.site_location_id == order.node.site_location_id
        });
        let policy = policy.unwrap();
        let period = policy
            .period_order_days
            .filter(|_| policy.lot_sizing_rule == LotSizingRule::Poq);
        let window = u64::from(policy.combine_days.max(period.unwrap_or(0)));
        let group = PastGroup {
            node: order.node.clone(),
            group: origin.group,
        };
        let end = origin.group.end;
        let end = end.unwrap_or_else(|| after(origin.group.first_day, window.max(1)));
        if today < end && !history.groups.contains(&group) {
            history.groups.push(group);
        }
        if let Some(input) = &mut s.capacity
            && (case.history || !real.arrived)
        {
            let rows = real.lot.booked.iter();
            let rows = rows.map(|(center, seconds, booked)| ReleasedOperation {
                work_center_id: center,
                open_s: if real.started.is_some() { 0 } else { *seconds },
                booked,
            });
            input.add_released_order(rows, today).unwrap();
        }
        let mut supply = supply(real);
        if !case.history {
            // The database finds the first need in the pegs of the run, and the day of a
            // late refill in its message.
            supply.wanted_date = real.lot.need.filter(|date| *date < order.available_date);
            supply.refill_date = real.lot.refill;
        }
        let (supply_type, id) = (supply.supply_type, supply.id.clone());
        if !real.arrived {
            s.supplies.push(supply);
        }
        // A refill covers the days after its plan date too.
        let covers = if order.trigger_type == TriggerType::SafetyStockRefill {
            after(origin.plan_date, window)
        } else {
            origin.plan_date
        };
        let early = real.arrived && covers > today;
        let taken = real.started.is_some();
        let mut past = PastOrder {
            supply: SupplyRef::External {
                supply_type,
                id: id.clone(),
            },
            node: order.node.clone(),
            origin: origin.clone(),
            release_date: order.release_date,
            open_parts: Vec::new(),
            early_units: if early { real.good } else { Decimal::ZERO },
            early_parts: Vec::new(),
        };
        for (i, part) in real.lot.parts.iter().enumerate() {
            if taken {
                if origin.plan_release > today {
                    past.early_parts.push(EarlyPart {
                        node: part.node.clone(),
                        line_path: part.line_path.clone(),
                        quantity: part.quantity,
                    });
                }
                continue;
            }
            let work = order.order_type == OrderType::Work;
            let demand = if work {
                DemandRef::WorkOrderOperationLine(key(&format!("{}/{i}", real.id)))
            } else {
                DemandRef::TransferOrderLine(key(&real.id))
            };
            if work {
                past.open_parts.push(OpenPart {
                    demand: demand.clone(),
                    line_path: part.line_path.clone(),
                });
            }
            s.demands.push(DemandOccurrence {
                durable_key: format!("order:{}/{i:03}", real.id),
                demand,
                node: part.node.clone(),
                need_date: order.release_date,
                quantity: part.quantity,
                fulfilled_qty: Decimal::ZERO,
                priority: 0,
                enables_supply: Some(if work {
                    EnabledSupply::WorkOrder(id.clone())
                } else {
                    EnabledSupply::TransferAwaitingDispatch(id.clone())
                }),
                parent: None,
                bom_operation_line_id: None,
            });
        }
        if !real.arrived || early || !past.early_parts.is_empty() {
            history.orders.push(past);
        }
    }
    s.history = Some(if case.history {
        history
    } else {
        PlanHistory::default()
    });
    s
}

fn supply(real: &Real) -> SupplyOccurrence {
    let order = &real.lot.order;
    SupplyOccurrence {
        mrp_dates: None,
        durable_key: format!("order:{}", real.id),
        supply_type: match order.order_type {
            OrderType::Purchase => SupplyType::PurchaseOrderLine,
            OrderType::Work => SupplyType::WorkOrder,
            OrderType::Transfer if real.started.is_none() => SupplyType::TransferAwaitingDispatch,
            OrderType::Transfer => SupplyType::TransferInTransit,
        },
        id: key(&real.id),
        node: order.node.clone(),
        remaining_qty: order.quantity,
        received_qty: Decimal::ZERO,
        withheld_qty: Decimal::ZERO,
        start_qty: Some(order.start_qty).filter(|&start| start != order.quantity),
        started: order.order_type == OrderType::Work && real.started.is_some(),
        fixed_receipt_date: Some(order.receipt_date),
        wanted_date: None,
        refill_date: None,
        revised_eta_date: None,
        available_date: Some(order.available_date),
        start_date: Some(order.release_date),
        remaining_run_days: Some(1),
        gr_processing_days: 0,
        firm_planned_order_type: None,
        src_site_location_id: order.src_site_location_id.clone(),
        item_source_id: None,
        vendor_id: None,
        bom_id: order.bom_id.clone(),
        vendor_calendar_id: None,
    }
}

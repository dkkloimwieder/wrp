//! Check promises against the supplies of fresh plans.
use super::balances::{set_a, set_b};
use chrono::NaiveDate;
use mrp_core::{
    DemandOccurrence, DemandRef, EnabledSupply, ExtKey, PlannedOrderId, PlanningResult,
    PlanningSnapshot, PoolNodeKey, SupplyRef, plan,
    promise::{Options, atp, ctp},
    schedule::CalendarIndex,
};
use rust_decimal::Decimal;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

fn coverage(s: &PlanningSnapshot, p: &PlanningResult, id: &DemandRef) -> Option<NaiveDate> {
    let r = p.requirement(id)?;
    let mut units = Decimal::ZERO;
    let mut last = s.snapshot_date;
    for peg in p.pegs(r.id) {
        if peg.supply_uncertain {
            return None;
        }
        units += peg.pegged_qty;
        last = last.max(peg.effective_avail_date.unwrap_or(s.snapshot_date));
    }
    (units == r.required_qty).then_some(last)
}

// These plants have no reservations, expiring stock or overdue orders.
fn balances(
    s: &PlanningSnapshot,
    n: &PoolNodeKey,
    result: &PlanningResult,
    planned: bool,
) -> BTreeMap<NaiveDate, Decimal> {
    let mut stock: Decimal = s
        .opening_stock
        .iter()
        .filter(|r| r.node == *n)
        .map(|r| r.free_qty)
        .sum();
    let mut changes = BTreeMap::<NaiveDate, Decimal>::new();
    'orders: for r in s.supplies.iter().filter(|r| r.node == *n) {
        let mut date = r.available_date.unwrap();
        if let Some(days) = r.remaining_run_days {
            let calendars = CalendarIndex::new(s).unwrap();
            let site = calendars.site(&n.site_location_id).unwrap();
            let start = site.next_working_day(r.start_date.unwrap()).unwrap();
            date = date.max(site.add_working_days(start, days).unwrap());
            for input in result
                .requirements
                .iter()
                .filter(|i| i.enables_supply == r.dependent_order())
            {
                let Some(ready) = input.projected_coverage_date else {
                    continue 'orders;
                };
                let mut work = site.next_working_day(input.need_date).unwrap();
                let mut late = 0;
                while work < ready {
                    late += 1;
                    work = site.add_working_days(work, 1).unwrap();
                }
                if late > 0 {
                    date = date.max(
                        site.add_working_days(r.fixed_receipt_date.unwrap(), late)
                            .unwrap(),
                    );
                }
            }
        }
        if let Some(peg) = result.peggings.iter().find(|peg| {
            peg.supply
                == mrp_core::SupplyRef::External {
                    supply_type: r.supply_type,
                    id: r.id.clone(),
                }
        }) {
            let Some(arrival) = peg.effective_avail_date else {
                continue;
            };
            date = arrival;
        }
        *changes.entry(date).or_default() += r.remaining_qty;
    }
    if planned {
        for order in &result.planned_orders {
            if order.node == *n
                && let Some(date) = order.projected_available_date
            {
                *changes.entry(date).or_default() += order.quantity;
            }
        }
        for row in result.requirements.iter().filter(|r| r.node == *n) {
            *changes
                .entry(row.need_date.max(s.snapshot_date))
                .or_default() -= row.required_qty;
        }
    } else {
        // Each kit in these plants takes one unit of each of the first two subassemblies.
        for row in s.demands.iter().filter(|r| {
            r.node == *n
                || (r.node.item_id.0 == "kit"
                    && matches!(n.item_id.0.as_str(), "sub0" | "sub1")
                    && r.node.site_location_id == n.site_location_id)
        }) {
            *changes.entry(row.need_date).or_default() -= row.quantity;
        }
    }
    s.snapshot_date
        .iter_days()
        .take_while(|d| *d <= s.calc_horizon_date)
        .map(|day| {
            stock += changes.get(&day).copied().unwrap_or_default();
            (day, stock)
        })
        .collect()
}

// Start at each late job and carry its identity forward to each customer.
#[derive(Default)]
struct Late {
    sales: BTreeMap<DemandRef, BTreeSet<PlannedOrderId>>,
    lots: BTreeSet<PlannedOrderId>,
}
fn late(p: &PlanningResult) -> Late {
    let mut result = Late::default();
    let rows: BTreeMap<_, _> = p.requirements.iter().map(|r| (r.id, r)).collect();
    let orders: BTreeMap<_, _> = p.planned_orders.iter().map(|o| (o.id, o)).collect();
    let mut users = BTreeMap::<_, Vec<_>>::new();
    for peg in &p.peggings {
        let row = rows[&peg.requirement_id];
        if let SupplyRef::Planned(id) = peg.supply {
            users.entry(id).or_default().push(row);
        }
        if let Some(EnabledSupply::PlannedOrder(job)) = row.enables_supply
            && (peg.supply_uncertain
                || peg
                    .effective_avail_date
                    .is_some_and(|d| d > orders[&job].release_date))
        {
            result.lots.insert(job);
        }
    }
    for r in &p.requirements {
        if let Some(EnabledSupply::PlannedOrder(id)) = r.enables_supply
            && r.uncovered_qty > Decimal::ZERO
        {
            result.lots.insert(id);
        }
    }
    for &lot in &result.lots {
        let mut seen = BTreeSet::new();
        let mut todo = vec![lot];
        while let Some(id) = todo.pop() {
            if !seen.insert(id) {
                continue;
            }
            for row in users.get(&id).into_iter().flatten() {
                if let Some(EnabledSupply::PlannedOrder(parent)) = row.enables_supply {
                    todo.push(parent);
                } else if matches!(row.demand, DemandRef::SalesOrderLine(_)) {
                    result
                        .sales
                        .entry(row.demand.clone())
                        .or_default()
                        .insert(lot);
                }
            }
        }
    }
    result
}

fn parts_ok(
    base: &PlanningResult,
    p: &PlanningResult,
    firm: &BTreeSet<DemandRef>,
    new: &DemandRef,
) -> bool {
    let old = late(base);
    let now = late(p);
    let mut checked = BTreeSet::new();
    for (id, lots) in now.sales {
        if &id == new || (firm.contains(&id) && !old.sales.contains_key(&id)) {
            checked.extend(lots);
        }
    }
    let key = |o: &mrp_core::PlannedOrder| {
        (
            o.node.item_id.clone(),
            o.node.site_location_id.clone(),
            o.item_source_id.clone(),
            o.quantity,
            o.mrp_start_date,
            o.mrp_due_date,
            o.release_date,
        )
    };
    let mut counts = BTreeMap::new();
    for o in &base.planned_orders {
        if old.lots.contains(&o.id) {
            *counts.entry(key(o)).or_insert(0) += 1;
        }
    }
    for o in &p.planned_orders {
        if checked.contains(&o.id) {
            let count = counts.entry(key(o)).or_default();
            if *count == 0 {
                return false;
            }
            *count -= 1;
        }
    }
    true
}

fn valid(
    s: &PlanningSnapshot,
    line: &DemandOccurrence,
    firm: &BTreeSet<DemandRef>,
    base: &PlanningResult,
    date: NaiveDate,
    floor: Decimal,
) -> Result<(), &'static str> {
    let mut copy = s.clone();
    copy.demands.push(DemandOccurrence {
        need_date: date,
        ..line.clone()
    });
    let p = plan(&copy).unwrap();
    if coverage(&copy, &p, &line.demand).is_none_or(|d| d > date) {
        return Err("coverage");
    }
    for id in firm {
        let due = base.requirement(id).unwrap().need_date;
        let limit = due.max(coverage(s, base, id).unwrap_or(due));
        if coverage(&copy, &p, id).is_none_or(|d| d > limit) {
            return Err("firm");
        }
    }
    if floor > Decimal::ZERO {
        let before = balances(s, &line.node, base, true);
        for (day, stock) in balances(&copy, &line.node, &p, true) {
            if stock < floor.min(before[&day]) {
                return Err("safety");
            }
        }
    }
    if !parts_ok(base, &p, firm, &line.demand) {
        return Err("parts");
    }
    Ok(())
}

fn check_atp(base: &PlanningResult, s: &PlanningSnapshot, n: &PoolNodeKey, floor: Decimal) {
    let free = atp(s, n, Options::default()).unwrap();
    let stock = balances(s, n, base, false);
    for day in [
        s.snapshot_date,
        mrp_core::fixture::day(45),
        s.display_horizon_date,
    ] {
        let least = stock.range(day..).map(|(_, v)| *v).min().unwrap();
        assert_eq!(
            free.get(&day),
            Some(&(least - floor).max(Decimal::ZERO)),
            "{n:?} {day}"
        );
        assert!(least - free[&day] - Decimal::ONE < floor);
    }
}

fn audit(label: &str, plants: fn(u64) -> PlanningSnapshot, count: u64) {
    let start = Instant::now();
    let mut total = 0;
    let mut maximum = 0;
    let mut refused = 0;
    for seed in 0..count {
        let s = plants(seed);
        assert!(s.capacity.is_some());
        let sales: Vec<_> = s
            .demands
            .iter()
            .filter(|r| matches!(r.demand, DemandRef::SalesOrderLine(_)))
            .collect();
        let firm = sales
            .iter()
            .skip(1)
            .step_by(2)
            .map(|r| r.demand.clone())
            .collect();
        let line = DemandOccurrence {
            demand: DemandRef::SalesOrderLine(ExtKey("new".into())),
            durable_key: "sale:new".into(),
            need_date: s.snapshot_date,
            ..sales[0].clone()
        };
        let floor = s
            .policies
            .iter()
            .find(|p| {
                p.item_id == line.node.item_id && p.site_location_id == line.node.site_location_id
            })
            .unwrap()
            .safety_stock_qty;
        let base = plan(&s).unwrap();
        check_atp(&base, &s, &line.node, floor);
        if let Some(stock) = s.opening_stock.first() {
            let n = &stock.node;
            let policy = s
                .policies
                .iter()
                .find(|p| p.item_id == n.item_id && p.site_location_id == n.site_location_id)
                .unwrap();
            check_atp(&base, &s, n, policy.safety_stock_qty);
        }
        let calendar = CalendarIndex::new(&s).unwrap();
        let site = calendar.site(&line.node.site_location_id).unwrap();

        let answer = ctp(&s, std::slice::from_ref(&line), &firm, Options::default()).unwrap();
        total += answer.calculations;
        maximum = maximum.max(answer.calculations);
        let check = |day| valid(&s, &line, &firm, &base, day, floor);
        if let Ok(date) = answer.lines[0].date {
            assert!(
                date >= line.need_date
                    && date <= s.display_horizon_date
                    && (date == line.need_date || site.is_working_day(date))
            );
            assert_eq!(check(date), Ok(()), "set {label} seed {seed} date {date}");
            if date > line.need_date {
                let prev = site
                    .prev_working_day(date.pred_opt().unwrap())
                    .unwrap()
                    .max(line.need_date);
                assert!(
                    check(prev).is_err(),
                    "set {label} seed {seed} earlier {prev}"
                );
            }
        } else {
            refused += 1;
            let mut day = site.prev_working_day(s.display_horizon_date).unwrap();
            let mut reasons = Vec::new();
            for _ in 0..5 {
                let outcome = check(day);
                assert!(outcome.is_err(), "set {label} seed {seed} refused {day}");
                reasons.push(outcome.unwrap_err());
                day = site.prev_working_day(day.pred_opt().unwrap()).unwrap();
            }
            eprintln!("refused {label} {seed} {reasons:?}");
        }
    }
    eprintln!(
        "set {label} {count} refused {refused} total {total} maximum {maximum} time {:?}",
        start.elapsed()
    );
}
#[test]
fn promise_a() {
    audit("A", set_a, 20);
}
#[test]
fn promise_b() {
    audit("B", set_b, 20);
}
#[test]
#[ignore = "Measure both full sets for the promise report"]
fn promise_full() {
    std::thread::scope(|scope| {
        scope.spawn(|| audit("A", set_a, 100));
        audit("B", set_b, 100);
    });
}

//! Daily plans of case C from the first plan through shipment.
#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "the fixed plant must run and a failed comparison prints the daily balances"
)]

use chrono::NaiveDate;
use mrp_core::{
    CombineStart, Netting, PlanningResult, PoolNodeKey, SupplyType, fixture::day_table, plan,
};
use rust_decimal::Decimal;
use sim_core::{
    engine::{Loss, RandomEvents},
    fixture::{
        date,
        follow::{Change, Followed, follow_change, follow_with},
        plant::case_c_with_safety_stock,
    },
    random::Trial,
    settings::Events,
};
use std::{collections::BTreeMap, sync::OnceLock};

#[derive(Clone, Copy, Debug)]
enum Event {
    Quiet,
    Move(i64),
    Early,
    Late,
    Scrap,
    Add(u32),
    Cancel,
}

type Units = BTreeMap<String, Decimal>;
struct Run {
    log: Followed,
    plans: Vec<PlanningResult>,
    totals: Vec<Units>,
    counts: Vec<BTreeMap<String, usize>>,
    nodes: BTreeMap<String, PoolNodeKey>,
}

fn run(event: Event) -> Run {
    let mut plant = case_c_with_safety_stock();
    plant.days = 70;
    let mut random = RandomEvents::new(Trial { seed: 1, number: 1 }, &Events::default()).unwrap();
    let change = match event {
        Event::Add(d) => {
            plant.sale("pump", 4, d);
            Change::Add(date(7))
        }
        Event::Cancel => Change::Cancel(date(7)),
        Event::Move(days) => Change::Move(days),
        Event::Early => {
            random.early_job = Some("shaft".into());
            Change::None
        }
        Event::Late => {
            random.late_purchase = Some(("steel".into(), 5));
            Change::None
        }
        Event::Scrap => {
            random = random.with_losses(vec![Loss {
                item: "shaft".into(),
                site: "main".into(),
                job: 1,
                operation: 0,
                units: Decimal::ONE,
            }]);
            Change::None
        }
        Event::Quiet => Change::None,
    };
    let mut input = plant.inputs().unwrap();
    input.inputs.snapshot.netting = Netting::MrpDates {
        combine_start: CombineStart::Fixed,
    };
    let p = &mut input.settings.policies[0];
    p.replan_days = 1;
    p.schedule_days = Some(1);
    p.release_days = Some(7);
    p.combine_start = Some(CombineStart::Fixed);
    p.open_order_tolerance_days = Some(5);
    p.capacity_period_days = Some(1);
    let sales = plant.sale_names();
    let log = match change {
        Change::None => follow_with(&input, &sales, Some(&random)),
        _ => follow_change(&input, &sales, change),
    }
    .unwrap();
    assert!(
        log.world.sales().iter().all(|s| s.shipped_at.is_some()),
        "{event:?} unshipped sale"
    );
    let plans: Vec<_> = log.inputs.iter().map(|s| plan(s).unwrap()).collect();
    let names = &input.factory.names.items;
    let nodes = plans[0]
        .planned_orders
        .iter()
        .map(|o| (names[&o.node.item_id].clone(), o.node.clone()))
        .collect();
    // Each release counts once, even after its receipt leaves the snapshot.
    let mut released = Units::new();
    let mut totals = vec![];
    let mut issued = BTreeMap::<String, usize>::new();
    let mut counts = vec![];
    for (i, day) in log.days.iter().enumerate() {
        if i > 0 {
            for lot in &log.days[i - 1].view.planned {
                if day.progress.released.contains_key(&lot.id) {
                    *issued.entry(lot.place.0.clone()).or_default() += 1;
                    *released.entry(lot.place.0.clone()).or_default() += lot.quantity;
                }
            }
        }
        let mut count = issued.clone();
        let mut all = released.clone();
        for lot in &day.view.planned {
            *count.entry(lot.place.0.clone()).or_default() += 1;
            *all.entry(lot.place.0.clone()).or_default() += lot.quantity;
        }
        totals.push(all);
        counts.push(count);
    }
    Run {
        log,
        plans,
        totals,
        counts,
        nodes,
    }
}

fn base() -> &'static Run {
    static BASE: OnceLock<Run> = OnceLock::new();
    BASE.get_or_init(|| run(Event::Quiet))
}

impl Run {
    fn fail(&self, i: usize, item: &str, why: &str) -> ! {
        let mut text = format!("day {i}, {item}, {why}\n");
        for j in i.saturating_sub(1)..=(i + 1).min(self.plans.len() - 1) {
            for (name, r) in [("a", base()), ("event", self)] {
                let s = &r.log.inputs[j];
                text += &format!(
                    "{name} {}\n{}",
                    s.snapshot_date,
                    day_table(s, &r.nodes[item]).unwrap()
                );
            }
        }
        panic!("{text}")
    }
    fn check(&self, event: Event, from: usize, extra: &[(&str, i32)]) {
        let mut moved = 0;
        for (i, p) in self.plans.iter().enumerate().skip(from) {
            let reference = if matches!(event, Event::Quiet) { 0 } else { i };
            let mut expected = base().totals[reference].clone();
            if extra.is_empty() {
                for (item, count) in &self.counts[i] {
                    let planned = base().counts[reference][item];
                    if *count > planned {
                        self.fail(
                            i,
                            item,
                            &format!("{event:?} expected at most {planned} orders, got {count}"),
                        );
                    }
                }
            }
            for &(item, q) in extra {
                *expected.get_mut(item).unwrap() += Decimal::from(q);
            }
            for (item, q) in expected {
                let units = self.totals[i].get(&item).copied().unwrap_or_default();
                if units != q && !(matches!(event, Event::Cancel) && units < q) {
                    self.fail(
                        i,
                        &item,
                        &format!("{event:?} expected {q} units, got {units}"),
                    );
                }
            }
            let old = if matches!(event, Event::Quiet) {
                &self.plans[i - 1]
            } else {
                &base().plans[i]
            };
            let mut dates = BTreeMap::<_, Vec<_>>::new();
            for o in &old.planned_orders {
                if matches!(event, Event::Quiet)
                    && self.log.days[i]
                        .progress
                        .released
                        .contains_key(&format!("PLAN-{}", o.id.0))
                {
                    continue;
                }
                dates
                    .entry((&o.node, &o.item_source_id, o.quantity))
                    .or_default()
                    .push((
                        o.mrp_start_date,
                        o.mrp_due_date,
                        o.release_date,
                        o.receipt_date,
                    ));
            }
            for o in &p.planned_orders {
                let key = (&o.node, &o.item_source_id, o.quantity);
                let target = (
                    o.mrp_start_date,
                    o.mrp_due_date,
                    o.release_date,
                    o.receipt_date,
                );
                let list = dates.entry(key).or_default();
                if let Some(j) = list.iter().position(|d| *d == target) {
                    list.swap_remove(j);
                } else if !list.is_empty() {
                    list.pop();
                    moved += 1;
                } else if matches!(event, Event::Quiet) {
                    let item = self.nodes.iter().find(|(_, n)| **n == o.node).unwrap().0;
                    self.fail(i, item, "new lot or changed quantity or source");
                }
            }
        }
        println!("{event:?} moved preview dates {moved}");
    }
}

#[test]
fn a() {
    let a = base();
    a.check(Event::Quiet, 1, &[]);
    for i in 1..a.plans.len() {
        let day = &a.log.days[i];
        for s in &a.log.inputs[i].supplies {
            let id = format!(
                "{}-{}",
                if s.supply_type == SupplyType::WorkOrder {
                    "WO"
                } else {
                    "PO"
                },
                s.id.0
            );
            let real = day.view.released.iter().find(|o| o.id == id).unwrap();
            let prior = &a.log.days[i - 1].view;
            let old = day
                .progress
                .released
                .iter()
                .find(|(_, v)| **v == id)
                .map_or(&id, |(k, _)| k);
            let before = prior
                .planned
                .iter()
                .chain(&prior.released)
                .find(|o| o.id == *old)
                .unwrap();
            let dates = if old == &id {
                a.log.inputs[i - 1]
                    .supplies
                    .iter()
                    .find(|r| r.id == s.id)
                    .unwrap()
                    .mrp_dates
            } else {
                let o = a.plans[i - 1]
                    .planned_orders
                    .iter()
                    .find(|o| format!("PLAN-{}", o.id.0) == *old)
                    .unwrap();
                Some(mrp_core::MrpDates {
                    start: o.mrp_start_date.unwrap(),
                    due: o.mrp_due_date.unwrap(),
                })
            };
            if real.quantity != before.quantity
                || real.source != before.source
                || dates != s.mrp_dates
            {
                a.fail(i, &real.place.0, "firm order changed");
            }
        }
    }
}
#[test]
fn b() {
    for days in [1, 3] {
        let event = Event::Move(days);
        let r = run(event);
        let (i, s, old) = r
            .log
            .inputs
            .iter()
            .enumerate()
            .find_map(|(i, input)| {
                input.supplies.iter().find_map(|s| {
                    let old = base().log.inputs[i]
                        .supplies
                        .iter()
                        .find(|o| o.id == s.id)?;
                    (s.revised_eta_date != old.revised_eta_date).then_some((i, s, old))
                })
            })
            .unwrap();
        let before = old.revised_eta_date.unwrap();
        let after = s.revised_eta_date.unwrap();
        assert_eq!((after - before).num_days(), days);
        let hours = |r: &Run, d: NaiveDate| {
            r.log.inputs[i]
                .capacity
                .as_ref()
                .unwrap()
                .stored_operations
                .iter()
                .filter_map(|o| o.days.get(&d))
                .sum::<i64>()
        };
        assert_eq!(hours(&r, after) - hours(base(), after), 14400);
        assert_eq!(hours(base(), before) - hours(&r, before), 14400);
        r.check(event, i, &[]);
    }
}
#[test]
fn c() {
    let r = run(Event::Early);
    assert!(r.log.completed.iter().any(|(k, (_, start, end))| {
        base()
            .log
            .completed
            .get(k)
            .is_some_and(|(_, a, b)| a == start && end < b)
    }));
    r.check(Event::Early, 0, &[]);
}
#[test]
fn d() {
    let r = run(Event::Late);
    assert!(r.log.inputs.iter().any(|s| s.supplies.iter().any(|o| {
        o.node == r.nodes["steel"]
            && o.wanted_date
                .zip(o.fixed_receipt_date)
                .is_some_and(|(a, b)| (b - a).num_days() == 5)
    })));
    r.check(Event::Late, 0, &[]);
}
#[test]
fn e() {
    let r = run(Event::Scrap);
    let i = r
        .totals
        .iter()
        .enumerate()
        .position(|(i, t)| *t != base().totals[i])
        .unwrap();
    // One shaft is lost. Its refill lot has four shafts and takes four steel.
    r.check(Event::Scrap, i, &[("shaft", 4), ("steel", 4)]);
}
fn sale(d: u32) {
    let event = Event::Add(d);
    let r = run(event);
    r.check(
        event,
        7,
        &[
            ("pump", 4),
            ("bolt", 16),
            ("motor", 4),
            ("shaft", 4),
            ("wire", 12),
            ("steel", 4),
        ],
    );
    for (s, b) in r.log.world.sales().iter().zip(base().log.world.sales()) {
        let shipped = |s: &sim_core::world::Sale| {
            date(u32::try_from(s.shipped_at.unwrap().0 / 86400).unwrap())
        };
        if shipped(s) > s.order.need_date.max(shipped(b)) {
            let item = r.nodes.iter().find(|(_, n)| **n == s.order.node).unwrap().0;
            r.fail(
                usize::try_from((s.order.need_date - date(0)).num_days()).unwrap(),
                item,
                "existing sale shipped late",
            );
        }
    }
}
#[test]
fn f1() {
    sale(65)
}
#[test]
fn f2() {
    sale(39)
}
#[test]
fn g() {
    let r = run(Event::Cancel);
    r.check(Event::Cancel, 7, &[]);
    println!(
        "Cancellation day messages {}. Baseline {}",
        r.plans[7].actions.len(),
        base().plans[7].actions.len()
    );
    // Run-local IDs change when the last sale disappears.
    let first = r.plans.iter().enumerate().skip(7).find_map(|(i, p)| {
        p.actions
            .iter()
            .find(|m| {
                !base().plans[i].actions.iter().any(|old| {
                    old.action_type == m.action_type
                        && old.node == m.node
                        && old.reason == m.reason
                        && old.scheduled_date == m.scheduled_date
                        && old.suggested_date == m.suggested_date
                        && old.scheduled_qty == m.scheduled_qty
                        && old.suggested_qty == m.suggested_qty
                })
            })
            .map(|m| (i, m))
    });
    let Some((day, message)) = first else {
        r.fail(7, "pump", "no message after cancellation")
    };
    println!(
        "First different message on day {day} {:?} {}",
        message.action_type, message.reason
    );
}
#[test]
fn h() {
    let r = base();
    assert_eq!(plan(&r.log.inputs[7]).unwrap(), r.plans[7]);
}

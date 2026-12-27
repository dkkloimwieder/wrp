//! Each case changes one input. Days start at zero.
// (quantity, MRP release, MRP receipt) for steel, with a two-day lead.
// Two units in stock and five due on day ten leave three to buy.
const BASE: &[(u32, u32, u32)] = &[(3, 8, 10)];
// d. Losing one leaves only one in stock. Five less one is four.
const LOST: &[(u32, u32, u32)] = &[(4, 8, 10)];
// e. One extra leaves three in stock. Five less three is two.
const SPARE: &[(u32, u32, u32)] = &[(2, 8, 10)];
// f. A sale for four on day six takes both stock units and two new
// units. All five units on day ten now need a purchase.
const MIDDLE: &[(u32, u32, u32)] = &[(2, 4, 6), (5, 8, 10)];
// g. Cancel the only steel sale. The stock stays.
const CANCELED: &[(u32, u32, u32)] = &[];
// h. An open purchase of three covers day ten before the change.
// A new sale of four on day six takes two stock units. A new lot
// beats the open purchase. Two more are missing on day ten.
const EARLIER: &[(u32, u32, u32)] = &[(2, 4, 6), (2, 8, 10)];
// One independent purchase of wire with a one-day lead.
const WIRE: &[(u32, u32, u32)] = &[(1, 11, 12)];

use super::{random::Test, *};
use sim_core::{
    engine::RandomEvents,
    fixture::{
        date,
        dated::table,
        follow::{Followed, follow_with},
        midnight,
        plant::PlantInputs,
        purchase,
    },
    random::Trial,
    settings::{Events, LateVariant, Range},
};

const MODES: [Netting; 3] = [
    Netting::Present,
    Netting::MrpDates {
        combine_start: CombineStart::FirstNeed,
    },
    Netting::MrpDates {
        combine_start: CombineStart::Fixed,
    },
];

fn setup(p: &PlantSpec, mode: Netting) -> Test<PlantInputs> {
    let mut i = p.inputs()?;
    let policy = &mut i.settings.policies[0];
    policy.release_days = Some(7);
    policy.replan_days = 1;
    policy.schedule_days = Some(1);
    i.inputs.snapshot.netting = mode;
    Ok(i)
}

fn show(
    name: &str,
    a: &mrp_core::PlanningSnapshot,
    b: &mrp_core::PlanningSnapshot,
    node: &mrp_core::PoolNodeKey,
) -> Test {
    println!(
        "TABLE {name}\n{}END",
        table((a, &plan(a)?), (b, &plan(b)?), node)
    );
    Ok(())
}

type Lot = (
    Decimal,
    Option<chrono::NaiveDate>,
    Option<chrono::NaiveDate>,
);

fn orders(run: &Followed, i: &PlantInputs, item: &str) -> Test<Vec<Lot>> {
    let mut lots = Vec::new();
    for (s, progress) in run.inputs.iter().zip(
        run.days
            .iter()
            .skip(1)
            .map(|d| &d.progress)
            .chain([&run.last_progress]),
    ) {
        for o in plan(s)?.planned_orders {
            if i.factory.names.items[&o.node.item_id] == item
                && progress.released.contains_key(&format!("PLAN-{}", o.id.0))
            {
                lots.push((o.quantity, o.mrp_start_date, o.mrp_due_date));
            }
        }
    }
    lots.sort();
    Ok(lots)
}

#[test]
fn timing() -> Test {
    let mut errors = Vec::new();
    for name in ["a-early", "a-late", "b", "c1", "c5", "c10", "c10-floor"] {
        let c = name.starts_with('c');
        let mut p = PlantSpec::new(name, 24);
        p.station("bench", "main");
        p.buy("steel", "main", 2);
        if c {
            p.sale("steel", 3, 8);
            if name == "c10-floor" {
                p.goods[0].stock = 5;
            }
            p.make("other", "main", 1, &[("bench", 1)], &[]);
        } else {
            p.goods[0].stock = 1;
            p.make("pump", "main", 1, &[("bench", 16)], &[("steel", 1, 0)]);
            p.sale("pump", 1, 10);
            p.buy("other", "main", 1);
        }
        p.sale("other", 1, 15);
        for mode in MODES {
            let mut i = setup(&p, mode)?;
            if name == "c10-floor" {
                i.inputs.snapshot.policies[0].safety_stock_qty = 5.into();
            }
            if name == "b" {
                i.settings.policies[0].release_days = Some(0);
            }
            let base = follow(&i, &p.sale_names())?;
            let mut e = Events::default();
            let constant = |v: i32| Range::normal(v.into(), v.into());
            match name {
                "a-early" => e.run_time_pct = Some(constant(-50)),
                "a-late" => e.run_time_pct = Some(constant(50)),
                "b" => i.settings.policies[0].release_days = Some(7),
                _ => {
                    e.late_purchases = Some(LateVariant {
                        percent: Decimal::ONE_HUNDRED,
                        days: constant(match name {
                            "c1" => 1,
                            "c5" => 5,
                            _ => 10,
                        }),
                    })
                }
            }
            let events = RandomEvents::new(Trial { seed: 1, number: 1 }, &e)?;
            let run = follow_with(&i, &p.sale_names(), Some(&events))?;
            metrics::measure(name, &i, &run, 0, None)?;
            if c {
                let shipped = match name {
                    "c1" => 9,
                    "c5" => 13,
                    "c10" => 18,
                    _ => 8,
                };
                assert_eq!(run.world.sales()[0].shipped_at, Some(midnight(shipped)));
                if name == "c10-floor" {
                    for (day, units) in [(8, 5), (9, 2), (18, 5)] {
                        let row = run.inputs[day]
                            .opening_stock
                            .iter()
                            .find(|o| o.node == i.inputs.opening.sales[0].node)
                            .ok_or("steel stock")?;
                        assert_eq!(row.free_qty, Decimal::from(units));
                    }
                }
            } else {
                let (_, start, end) = run.completed.values().next().ok_or("missing job")?;
                let (_, normal, finish) =
                    base.completed.values().next().ok_or("missing base job")?;
                match name {
                    "b" => assert!(start < normal),
                    "a-early" => assert_eq!(end.0 - finish.0, -86400),
                    _ => assert_eq!(end.0 - finish.0, 86400),
                }
            }
            let item = if c { "steel" } else { "pump" };
            let day = match name {
                "a-late" => 4,
                "a-early" | "b" => 3,
                _ => 8,
            };
            let node = &i.inputs.opening.sales[0].node;
            if mode == MODES[2] {
                show(
                    name,
                    &base.inputs[day],
                    &run.inputs[day],
                    if name == "b" {
                        &i.inputs.opening.stock[0].0
                    } else {
                        node
                    },
                )?;
            }
            if mode != Netting::Present {
                for x in [item, "other"] {
                    if orders(&base, &i, x)? != orders(&run, &i, x)? {
                        errors.push(format!("{name} {mode:?} {x}"));
                    }
                }
                for ([a, b], d) in run.inputs.array_windows().zip(run.days.iter().skip(1)) {
                    let diff = compare((a, &plan(a)?), (b, &plan(b)?), &d.progress, None)?;
                    if diff.mrp > 0 {
                        errors.push(format!("{name} {mode:?} {}", diff.table));
                    }
                }
            }
        }
    }
    assert!(errors.is_empty(), "{errors:?}");
    Ok(())
}

fn steel(name: &str, mode: Netting, after: bool) -> Test<(PlantInputs, Followed)> {
    let mut p = PlantSpec::new(name, 16);
    p.buy("steel", "main", 2);
    p.goods[0].stock = match (name, after) {
        ("d", true) => 1,
        ("e", true) => 3,
        _ => 2,
    };
    p.buy("wire", "main", 1);
    p.sale("wire", 1, 12);
    if name != "g" || !after {
        p.sale("steel", 5, 10);
    }
    if after && matches!(name, "f" | "h") {
        p.sale("steel", 4, 6);
    }
    let mut i = setup(&p, mode)?;
    if name == "h" {
        let mut po = purchase("steel", &i.inputs.opening.stock[0].0, 3, 10);
        po.vendor_id = i.inputs.snapshot.sources[0].vendor_id.clone();
        po.item_source_id = Some(i.inputs.snapshot.sources[0].id.clone());
        i.inputs.opening.purchases.push(po);
    }
    let r = follow(&i, &p.sale_names())?;
    Ok((i, r))
}

#[test]
fn changed_units() -> Test {
    let mut errors = Vec::new();
    for (name, expected) in [
        ("d", LOST),
        ("e", SPARE),
        ("f", MIDDLE),
        ("g", CANCELED),
        ("h", EARLIER),
    ] {
        for mode in MODES {
            let (_, mut before) = steel(name, mode, false)?;
            let (i, mut after) = steel(name, mode, true)?;
            // No release on day zero. Apply the single change before day one's plan.
            assert!(
                before.days[1].progress.released.is_empty()
                    && after.days[1].progress.released.is_empty()
            );
            std::mem::swap(&mut before.days[0], &mut after.days[0]);
            std::mem::swap(&mut before.inputs[0], &mut after.inputs[0]);
            let late = metrics::measure(name, &i, &after, 1, None)?;
            // Record the stage 1 stop separately from the hand calculation of MRP dates.
            if name == "h" {
                let arrival = if mode == Netting::Present { 6 } else { 10 };
                let sale = after
                    .world
                    .sales()
                    .iter()
                    .find(|s| s.order.need_date == date(6))
                    .ok_or("earlier sale")?;
                assert_eq!(sale.shipped_at, Some(midnight(arrival)));
                assert_eq!(late, usize::from(arrival == 10));
            } else {
                assert_eq!(late, 0);
            }
            if mode == MODES[2] {
                show(
                    name,
                    &after.inputs[0],
                    &after.inputs[1],
                    &i.inputs.opening.stock[0].0,
                )?;
            }
            if mode != Netting::Present {
                for (day, x, want) in [
                    (0, "steel", if name == "h" { CANCELED } else { BASE }),
                    (1, "steel", expected),
                    (0, "wire", WIRE),
                    (1, "wire", WIRE),
                ] {
                    let lots = plan(&after.inputs[day])?;
                    for lot in &lots.planned_orders {
                        // Step B links both new lots to the later sale in h.
                        if name == "h"
                            && day == 1
                            && i.factory.names.items[&lot.node.item_id] == "steel"
                        {
                            assert_eq!((lot.release_date, lot.receipt_date), (date(8), date(10)));
                        } else {
                            assert_eq!(Some(lot.release_date), lot.mrp_start_date);
                            assert_eq!(Some(lot.receipt_date), lot.mrp_due_date);
                        }
                    }
                    let mut found: Vec<_> = lots
                        .planned_orders
                        .into_iter()
                        .filter(|o| i.factory.names.items[&o.node.item_id] == x)
                        .map(|o| (o.quantity, o.mrp_start_date, o.mrp_due_date))
                        .collect();
                    let mut hand: Vec<_> = want
                        .iter()
                        .map(|&(q, s, d)| (q.into(), Some(date(s)), Some(date(d))))
                        .collect();
                    found.sort();
                    hand.sort();
                    if found != hand {
                        errors.push(format!(
                            "{name} {mode:?} {day} {x} {found:?} expected {hand:?}"
                        ));
                    }
                }
            }
        }
    }
    assert!(errors.is_empty(), "{errors:?}");
    Ok(())
}

#[test]
fn compare_plants() -> Test {
    for case in [case_a(), case_b(), case_c(), case_d(), group()]
        .into_iter()
        .map(|p| {
            let i = p.inputs()?;
            Ok((p, i))
        })
        .chain((0..200).map(|seed| random::plant(seed).map(|(p, i, _)| (p, i))))
    {
        let (p, mut i) = case?;
        let mut counts = Vec::new();
        for mode in MODES {
            i.inputs.snapshot.netting = mode;
            let policy = &mut i.settings.policies[0];
            policy.release_days = Some(7);
            policy.replan_days = 1;
            policy.schedule_days = Some(1);
            let run = follow(&i, &p.sale_names())?;
            counts.push(metrics::measure(&p.name, &i, &run, 0, None)?);
            if ["seed 2", "seed 67", "seed 85"].contains(&p.name.as_str()) {
                for (key, (due, start, end)) in &run.completed {
                    let seconds = end.0 - i.factory.clock.day(*due)?.first_midnight_at.0;
                    if seconds > 0 {
                        println!(
                            "JOB {} {mode:?} {key} {due} {start:?} {end:?} {seconds}",
                            p.name
                        );
                    }
                }
                println!(
                    "OPEN {} {mode:?} {} {}",
                    p.name,
                    random::late_work(&run),
                    run.world.jobs().len()
                );
            }
        }
        assert_eq!(counts, [0, 0, 0], "late lines in {}", p.name);
    }
    Ok(())
}

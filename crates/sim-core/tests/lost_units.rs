//! The share of the lost units that each order misses, and orders that stay complete.
//!
//! At each plan, an order misses a unit because of a loss if the unit comes late and would come
//! earlier without the loss. Each lost unit counts once at each level, in the order of the needs.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::losses::{losing, rate};
use common::{HOUR, Options, Plant, PlantBuilder, Run, hour, units};
use mrp_core::PoolNodeKey;
use rust_decimal::Decimal;
use sched_core::SchedTime;
use sim_core::engine::{Loss, RandomEvents};
use sim_core::fixture::{DAY_S, sale, settings};
use sim_core::ledger::Ledger;
use sim_core::planner::NoWatch;
use sim_core::random::{Generator, Trial};
use sim_core::settings::{Events, LateVariant, Range, StopVariant};
use sim_core::world::Opening;

const SHIFT: &[(i64, i64)] = &[(0, 8 * HOUR)];

fn decimal(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn day_of(at: SchedTime) -> i64 {
    at.0 / DAY_S
}

/// Units that the jobs of an item started, and units that they had planned, by creation.
fn jobs(run: &Run, item: &PoolNodeKey) -> Vec<Decimal> {
    let mut rows: Vec<_> = run.log.finished.iter().collect();
    rows.sort_by_key(|row| row.1);
    let rows = rows.into_iter().filter(|row| *row.2.node == *item);
    rows.map(|row| row.3).collect()
}

/// Number of jobs that ended before their start.
fn canceled(run: &Run) -> usize {
    let done: BTreeSet<_> = run.log.finished.iter().map(|row| row.1).collect();
    let created = run.log.created.iter().map(|row| row.1);
    created
        .filter(|id| !done.contains(id) && !run.world.jobs().contains_key(id))
        .count()
}

/// Runs a plant for both values of the setting: with short production first.
fn both(plant: &Plant, options: &Options<'_>) -> [Run; 2] {
    [true, false].map(|short_production| {
        plant.run(&Options {
            short_production,
            ..*options
        })
    })
}

fn all_whole(plant: &mut Plant, items: &[&PoolNodeKey]) {
    for item in items {
        plant.make_whole(&item.item_id);
    }
}

fn shipped_day(run: &Run, sale: usize) -> i64 {
    day_of(run.shipped(sale).unwrap())
}

/// Finding 1 of the review: a sale uses its share of the loss up.
#[test]
fn a_loss_behind_a_sale_cancels_no_other_order() {
    for (motors_sold, lost) in [(30, 30), (10, 10), (30, 5), (30, 1)] {
        let mut b = PlantBuilder::new(120);
        let [steel, motor, pump] = ["steel", "motor", "pump"].map(|name| b.item(name));
        let site = steel.site_location_id.clone();
        for name in ["motors", "pumps"] {
            b.station(name, &site, SHIFT, &[]);
        }
        let one = Decimal::ONE;
        b.make(&motor, 1, vec![rate(10, "motors", 25)], &[(&steel, one, 0)]);
        b.make(&pump, 1, vec![rate(10, "pumps", 25)], &[(&motor, one, 0)]);
        b.catalog.buy(&steel, 15);
        let mut plant = b.build(Opening {
            stock: vec![(steel.clone(), units(motors_sold + 2))],
            sales: vec![sale("1", &motor, motors_sold, 5), sale("2", &pump, 2, 9)],
            ..Opening::default()
        });
        all_whole(&mut plant, &[&steel, &motor, &pump]);
        let events = losing(&[(&motor, 1, 0, lost)], &Events::default());
        let [short, wait] = both(
            &plant,
            &Options {
                days: 40,
                release_days: 7,
                events: Some(&events),
                ..Options::default()
            },
        );
        let name = format!("{lost} of {motors_sold}");
        assert_eq!(canceled(&short), 0, "{name}");
        assert_eq!(
            jobs(&short, &pump).iter().sum::<Decimal>(),
            units(2),
            "{name}"
        );
        for sale in [0, 1] {
            assert!(short.shipped(sale).is_some());
            assert!(short.shipped(sale) <= wait.shipped(sale), "{name}");
        }
    }
}

/// Finding 2 of the review: the lines of one part share the loss.
#[test]
fn two_lines_of_one_part_miss_the_lost_units_only_once() {
    for release_days in [0, 14] {
        for (first, second, lost, expected) in [
            (10, 1, 10, 99),
            (10, 1, 11, 99),
            (10, 1, 12, 98),
            (1, 1, 2, 99),
            (1, 1, 3, 98),
            (1, 10, 10, 99),
        ] {
            let mut b = PlantBuilder::new(120);
            let [screw, pump] = ["screw", "pump"].map(|name| b.item(name));
            let site = screw.site_location_id.clone();
            for name in ["screws", "pumps"] {
                b.station(name, &site, SHIFT, &[]);
            }
            // New screws need a week, so they always come too late.
            let mut last = rate(20, "screws", 500);
            last.queue_s = 6 * 86_400;
            b.make(&screw, 8, vec![rate(10, "screws", 500), last], &[]);
            let steps = vec![rate(10, "pumps", 25), rate(20, "pumps", 25)];
            let lines = [(&screw, units(first), 0), (&screw, units(second), 1)];
            b.make(&pump, 1, steps, &lines);
            let mut plant = b.build(Opening {
                sales: vec![sale("1", &pump, 100, 20)],
                ..Opening::default()
            });
            all_whole(&mut plant, &[&screw, &pump]);
            let events = losing(&[(&screw, 1, 1, lost)], &Events::default());
            let run = plant.run(&Options {
                days: 50,
                release_days,
                short_production: true,
                events: Some(&events),
                ..Options::default()
            });
            let name = format!("{first} and {second}, {lost} lost, release {release_days}");
            assert_eq!(
                jobs(&run, &pump),
                [units(expected), units(100 - expected)],
                "{name}"
            );
            // The first job does not wait for the new screws at one of its operations.
            let new = run
                .log
                .finished
                .iter()
                .filter(|row| *row.2.node == screw)
                .nth(1);
            let ends = run.log.finished.iter().find(|row| *row.2.node == pump);
            assert!(ends.unwrap().0 < new.unwrap().0, "{name}");
            assert_eq!(canceled(&run), 0, "{name}");
            for item in [&screw, &pump] {
                assert_eq!(run.world.stock().balance(item).usable(), units(0), "{name}");
            }
        }
    }
}

/// Finding 3 of the review: an older order brings the late units, because MRP moved the needs.
#[test]
fn a_lot_misses_the_lost_units_also_if_an_older_job_replaces_them() {
    for open_again in [22, 26] {
        let mut b = PlantBuilder::new(120);
        let [motor, pump] = ["motor", "pump"].map(|name| b.item(name));
        let site = motor.site_location_id.clone();
        let closed: Vec<_> = (0..13).chain(14..open_again).collect();
        b.station("motors", &site, SHIFT, &closed);
        b.station("pumps", &site, SHIFT, &[]);
        // A job of 200 motors fills a shift, so the second one waits for the next open day.
        b.make(&motor, 10, vec![rate(10, "motors", 25)], &[]);
        b.make(
            &pump,
            1,
            vec![rate(10, "pumps", 25)],
            &[(&motor, units(1), 0)],
        );
        let days = [13, 22, 24, 33];
        let sales = days.map(|day| sale(&day.to_string(), &pump, 100, day));
        let mut plant = b.build(Opening {
            sales: sales.to_vec(),
            ..Opening::default()
        });
        all_whole(&mut plant, &[&motor, &pump]);
        let policies = plant.catalog.policies.iter_mut();
        for row in policies.filter(|row| row.item_id == motor.item_id) {
            row.combine_days = 10;
        }
        let events = losing(&[(&motor, 1, 0, 2)], &Events::default());
        let [short, wait] = both(
            &plant,
            &Options {
                days: 60,
                release_days: 7,
                events: Some(&events),
                ..Options::default()
            },
        );
        let name = format!("{open_again}: {:?}", jobs(&short, &pump));
        let first = jobs(&short, &pump);
        assert_eq!(
            first.iter().filter(|good| **good == units(98)).count(),
            1,
            "{name}"
        );
        assert_eq!(first.iter().sum::<Decimal>(), units(400), "{name}");
        assert_eq!((first.len(), canceled(&short)), (5, 0), "{name}");
        // 98 pumps do not wait for the closed station.
        let of_98 = short
            .log
            .finished
            .iter()
            .find(|row| row.3 == units(98) && *row.2.node == pump);
        assert!(day_of(of_98.unwrap().0) < i64::from(open_again), "{name}");
        assert!(shipped_day(&short, 1) <= shipped_day(&wait, 1), "{name}");
    }
}

/// Finding 3 of the second review: a lot from before the loss replaces nothing.
#[test]
fn a_planned_lot_that_moves_to_an_earlier_need_replaces_no_unit() {
    let mut b = PlantBuilder::new(120);
    let [steel, wire, motor, pump] = ["steel", "wire", "motor", "pump"].map(|name| b.item(name));
    let site = steel.site_location_id.clone();
    for name in ["wires", "motors", "pumps"] {
        b.station(name, &site, SHIFT, &[]);
    }
    let one = Decimal::ONE;
    b.make(&wire, 1, vec![rate(10, "wires", 25)], &[(&steel, one, 0)]);
    b.make(&motor, 2, vec![rate(10, "motors", 25)], &[(&wire, one, 0)]);
    b.make(&pump, 1, vec![rate(10, "pumps", 25)], &[(&motor, one, 0)]);
    b.catalog.buy(&steel, 9);
    let mut plant = b.build(Opening {
        stock: vec![(steel.clone(), units(200))],
        sales: vec![sale("1", &pump, 100, 35), sale("2", &pump, 100, 37)],
        ..Opening::default()
    });
    all_whole(&mut plant, &[&steel, &wire, &motor, &pump]);
    let lots = plant.catalog.sources.iter_mut();
    for source in lots.filter(|row| [&wire, &motor].iter().any(|n| n.item_id == row.item_id)) {
        source.order_multiple = Some(units(100));
        source.max_order_qty = Some(units(100));
    }
    let events = losing(&[(&motor, 1, 0, 2)], &Events::default());
    let [short, wait] = both(
        &plant,
        &Options {
            days: 60,
            release_days: 7,
            events: Some(&events),
            ..Options::default()
        },
    );
    let pumps = jobs(&short, &pump);
    assert_eq!(pumps, [100, 98, 2].map(units));
    let second = short
        .log
        .finished
        .iter()
        .find(|row| row.3 == units(98) && *row.2.node == pump);
    assert!(day_of(second.unwrap().0) <= 37, "{:?}", second.unwrap().0);
    assert_eq!(jobs(&wait, &pump), [units(100); 2]);
    assert_eq!(canceled(&short), 0);
}

/// Finding 1 of the second review: without its part, an order in kilograms ends.
#[test]
fn an_order_without_a_part_ends_and_gets_no_millionth() {
    for ratio in ["0.4", "0.6"] {
        for release_days in [0, 7] {
            let mut b = PlantBuilder::new(120);
            let [raw, base, can, mix] = ["raw", "base", "can", "mix"].map(|name| b.item(name));
            let site = raw.site_location_id.clone();
            for name in ["bases", "mixes"] {
                b.station(name, &site, SHIFT, &[]);
            }
            b.make(
                &base,
                1,
                vec![rate(10, "bases", 25)],
                &[(&raw, units(1), 0)],
            );
            let lines = [(&base, decimal(ratio), 0), (&can, decimal("0.01"), 0)];
            b.make(&mix, 1, vec![rate(10, "mixes", 25)], &lines);
            b.catalog.buy(&raw, 2);
            b.catalog.buy(&can, 2);
            let mut plant = b.build(Opening {
                sales: vec![sale("1", &mix, 100, 14)],
                ..Opening::default()
            });
            all_whole(&mut plant, &[&can]);
            let events = losing(&[(&base, 1, 0, 100)], &Events::default());
            let run = plant.run(&Options {
                days: 40,
                release_days,
                short_production: true,
                events: Some(&events),
                ..Options::default()
            });
            let name = format!("{ratio}, release {release_days}");
            assert_eq!(jobs(&run, &mix), [units(100)], "{name}");
            assert_eq!(run.log.placed.len(), 3, "{name}");
            assert!(run.shipped(0).is_some(), "{name}");
        }
    }
}

/// Finding 2 of the second review: a job starts whole units, also of an item in kilograms.
#[test]
fn a_start_with_fewer_parts_leaves_no_tiny_orders() {
    for whole in [true, false] {
        let mut b = PlantBuilder::new(120);
        let [a, p] = ["A", "P"].map(|name| b.item(name));
        b.station("M1", &a.site_location_id, SHIFT, &[]);
        b.make(&a, 1, vec![rate(10, "M1", 25)], &[(&p, units(1), 0)]);
        b.catalog.buy(&p, 5);
        let mut plant = b.build(Opening {
            sales: vec![sale("1", &a, 100, 10)],
            ..Opening::default()
        });
        if whole {
            all_whole(&mut plant, &[&a, &p]);
        }
        let more = Events {
            part_use_pct: Some(Range::normal(units(3), units(3))),
            ..Events::default()
        };
        let events = RandomEvents::new(Trial { seed: 1, number: 1 }, &more).unwrap();
        let run = plant.run(&Options {
            days: 60,
            release_days: 7,
            short_production: true,
            events: Some(&events),
            ..Options::default()
        });
        let made = jobs(&run, &a);
        assert!(made.iter().all(|good| *good >= Decimal::ONE), "{made:?}");
        assert!(made.iter().all(Decimal::is_integer), "{made:?}");
        assert_eq!(made.iter().sum::<Decimal>(), units(100));
        assert!(made.len() <= 3, "{made:?}");
    }
}

/// Finding 4 of the second review: a loss starts no lot before its planned start.
#[test]
fn a_time_fence_starts_no_lot_too_early() {
    let mut b = PlantBuilder::new(120);
    let [motor, pump] = ["motor", "pump"].map(|name| b.item(name));
    let site = motor.site_location_id.clone();
    for name in ["motors", "pumps"] {
        b.station(name, &site, SHIFT, &[]);
    }
    let mut last = rate(20, "motors", 25);
    last.queue_s = 8 * 86_400;
    b.make(&motor, 11, vec![rate(10, "motors", 25), last], &[]);
    b.make(
        &pump,
        1,
        vec![rate(10, "pumps", 25)],
        &[(&motor, units(1), 0)],
    );
    let mut plant = b.build(Opening {
        sales: vec![sale("1", &pump, 100, 35)],
        ..Opening::default()
    });
    all_whole(&mut plant, &[&motor, &pump]);
    let policies = plant.catalog.policies.iter_mut();
    for row in policies.filter(|row| row.item_id == pump.item_id) {
        row.planning_time_fence_days = 10;
    }
    let events = losing(&[(&motor, 1, 1, 2)], &Events::default());
    let run = plant.run(&Options {
        days: 34,
        short_production: true,
        events: Some(&events),
        ..Options::default()
    });
    assert_eq!(run.log.scrapped.len(), 1);
    assert!(run.log.scrapped[0].0 < hour(33, 0));
    let pumps = run.work(&pump);
    assert_eq!(pumps, [], "the lot starts on day 34 or later");
}

// ---- Random plants with one part for each item ----

/// What the plants of one random test have.
#[derive(Debug, Clone, Copy, Default)]
struct Kind {
    /// Some items use their part at two operations.
    two_lines: bool,
    /// The items have no whole units, and a unit needs a part of a unit.
    kilograms: bool,
}

const KINDS: [Kind; 3] = [
    Kind {
        two_lines: false,
        kilograms: false,
    },
    Kind {
        two_lines: true,
        kilograms: false,
    },
    Kind {
        two_lines: false,
        kilograms: true,
    },
];

/// A made item with its only part.
struct Made {
    node: PoolNodeKey,
    part: PoolNodeKey,
}

struct Forest {
    plant: Plant,
    options: Options<'static>,
    made: Vec<Made>,
    /// Lost units: position of the item, number of the job, operation and units.
    losses: Vec<(usize, u32, usize, i64)>,
}

/// Lot for lot, no stock and no yield. So each unit that stays in stock at the end is needless.
fn forest(seed: u64, kind: Kind) -> Forest {
    let mut random = Generator::new(seed);
    let mut below = |limit: u64| i64::try_from(random.next_u64() % limit).unwrap();
    let mut b = PlantBuilder::new(400);
    let raw = b.item("R");
    let site = raw.site_location_id.clone();
    for name in ["M0", "M1", "M2"] {
        b.station(name, &site, SHIFT, &[]);
    }
    let mut nodes = vec![raw.clone()];
    let mut made = Vec::new();
    let mut routes = Vec::new();
    for number in 0..4 + below(4) {
        let node = b.item(&format!("I{number}"));
        // The last items are more likely parts, so the plants have several levels.
        let last = i64::try_from(nodes.len()).unwrap() - 1;
        let part = nodes[usize::try_from((last - below(3)).max(0)).unwrap()].clone();
        let steps = 1 + below(3);
        let station = below(3);
        let mut route = Vec::new();
        for step in 0..steps {
            let mut row = rate(10 * (1 + i32::try_from(step).unwrap()), "M0", 5 + below(40));
            let name = sched_core::ExtKey(format!("M{}", (station + step) % 3));
            row.requirements[0].selector = sched_core::ResourceSelector::Specific(name);
            // Some goods need days between two operations, so new ones come late.
            row.queue_s = u64::try_from(below(3) * below(4)).unwrap() * 86_400;
            route.push(row);
        }
        let ratio = if kind.kilograms {
            decimal("0.7")
        } else {
            Decimal::ONE
        };
        let at = |step: i64| usize::try_from(step).unwrap();
        let mut lines = vec![(&part, ratio, at(below(3) % steps))];
        if kind.two_lines && below(2) == 0 {
            lines.push((&part, ratio, at(steps - 1)));
        }
        let days = 1 + u32::try_from(below(8)).unwrap();
        b.make(&node, days, route.clone(), &lines);
        routes.push(route.len());
        made.push(Made {
            node: node.clone(),
            part: part.clone(),
        });
        nodes.push(node);
    }
    b.catalog.buy(&raw, 1 + u32::try_from(below(6)).unwrap());
    let mut sales = Vec::new();
    for (index, item) in made.iter().enumerate() {
        let is_part = made.iter().any(|row| row.part == item.node);
        for number in 0..if is_part { below(3) } else { 1 + below(3) } {
            let day = u32::try_from(12 + below(25)).unwrap();
            sales.push(sale(
                &format!("{index}-{number}"),
                &item.node,
                1 + below(20),
                day,
            ));
        }
    }
    let mut plant = b.build(Opening {
        sales,
        ..Opening::default()
    });
    for node in nodes.iter().filter(|_| !kind.kilograms) {
        plant.make_whole(&node.item_id);
    }
    for row in &mut plant.catalog.policies {
        row.combine_days = [1, 1, 5, 10][usize::try_from(below(4)).unwrap()];
    }
    let mut losses = Vec::new();
    for (index, steps) in routes.iter().enumerate() {
        for job in 1..=3 {
            if below(3) == 0 {
                let operation = usize::try_from(below(3)).unwrap() % steps;
                losses.push((index, job, operation, 1 + below(8)));
            }
        }
    }
    let options = Options {
        days: 200,
        replan_days: 1 + u32::try_from(below(3)).unwrap(),
        release_days: [0, 7, 7, 20][usize::try_from(below(4)).unwrap()],
        ..Options::default()
    };
    Forest {
        plant,
        options,
        made,
        losses,
    }
}

impl Forest {
    fn events(&self, losses: bool, others: &Events) -> RandomEvents {
        let rows = self.losses.iter().filter(|_| losses);
        let rows = rows.map(|(index, job, operation, lost)| Loss {
            item: format!("number {}", self.made[*index].node.item_id.0),
            site: "number site".into(),
            job: *job,
            operation: *operation,
            units: units(*lost),
        });
        let trial = Trial { seed: 5, number: 1 };
        let events = RandomEvents::new(trial, others).unwrap();
        events.with_losses(rows.collect())
    }

    /// Units that the plan wanted and that no job made, for each made item.
    fn missing(&self, run: &Run) -> BTreeMap<PoolNodeKey, Decimal> {
        let mut sums = BTreeMap::new();
        for (id, (at, lot)) in &run.log.lots {
            let plan = run.plans.iter().find(|plan| plan.at == *at).unwrap();
            let lot = plan.plan.lots.iter().find(|row| row.id == *lot).unwrap();
            let done = run.log.finished.iter().find(|row| row.1 == *id);
            let good = done.map_or(units(0), |row| row.3);
            let node = PoolNodeKey::clone(&lot.node);
            *sums.entry(node).or_default() += lot.start_qty - good;
        }
        sums
    }

    /// Each unit that an order gives up belongs to a unit that its part lost, and each lost
    /// unit counts once. So the orders for a part give up at most what the part lost.
    fn check_reasons(&self, run: &Run, name: &str) -> Decimal {
        let missing = self.missing(run);
        let of = |node: &PoolNodeKey| missing.get(node).copied().unwrap_or_default();
        let own = |index: usize| -> Decimal {
            let rows = self.losses.iter().filter(|row| row.0 == index);
            rows.map(|row| units(row.3)).sum()
        };
        let mut all = Decimal::ZERO;
        let parts: BTreeSet<_> = self.made.iter().map(|row| &row.part).collect();
        for part in parts {
            let users = self.made.iter().enumerate();
            let users = users.filter(|(_, row)| row.part == *part);
            let given = users.map(|(n, row)| (of(&row.node) - own(n)).max(units(0)));
            let given: Decimal = given.sum();
            // A user in kilograms needs 0.7 of its part.
            let ratio = if self.plant.whole_items().is_empty() {
                decimal("0.7")
            } else {
                Decimal::ONE
            };
            assert!(
                given * ratio <= of(part) + decimal("0.0001"),
                "{name}: the users of {part:?} give up {given} units for {} lost ones",
                of(part)
            );
            all += given;
        }
        all
    }

    /// Units that the plans order above their own needs.
    ///
    /// MRP can order for an early need again if an open order comes much later. This has no
    /// connection with the loss, and it leaves units in stock.
    fn ordered_twice(run: &Run) -> BTreeMap<PoolNodeKey, Decimal> {
        let mut found = BTreeMap::new();
        for planned in &run.plans {
            let mut open = BTreeMap::<&PoolNodeKey, Decimal>::new();
            for row in &planned.plan.needs {
                *open.entry(&row.node).or_default() += row.quantity;
            }
            for row in &planned.input.opening_stock {
                *open.entry(&row.node).or_default() -= row.free_qty;
            }
            for row in &planned.input.supplies {
                *open.entry(&row.node).or_default() -= row.remaining_qty;
            }
            for (node, missing) in open {
                let more = planned.ordered(node) - missing.max(units(0));
                assert!(more >= units(0), "{node:?} misses units");
                if more > units(0) {
                    *found.entry(node.clone()).or_default() += more;
                }
            }
        }
        found
    }

    /// All goods ship, nothing is left, and no unit and no money is lost.
    fn check_end(&self, run: &Run, options: &Options<'_>, name: &str) -> usize {
        let twice = Self::ordered_twice(run);
        assert!(
            run.world
                .sales()
                .iter()
                .all(|sale| sale.shipped_at.is_some()),
            "{name}"
        );
        assert!(run.world.jobs().is_empty(), "{name}");
        for (node, balance) in run.world.stock().iter() {
            // Two orders in place of one can round twice.
            let limit = if self.plant.whole_items().is_empty() {
                decimal("0.0001")
            } else {
                units(0)
            };
            let rest = balance.usable() + balance.processing();
            let twice = twice.get(node).copied().unwrap_or_default();
            assert!(
                rest <= limit + twice,
                "{name}: {rest} units of {node:?} are left"
            );
        }
        for (_, id, job, good) in &run.log.finished {
            assert_eq!(job.start_qty, *good + job.scrapped(), "{name}: {id:?}");
            assert!(job.quantity <= *good, "{name}: {id:?}");
        }
        let basis = self.plant.costs(&settings(options.days, &["base"]));
        let mut ledger = Ledger::new(&basis, &self.plant.world()).unwrap();
        let prepared = self.plant.prepare(options);
        let mut planner = prepared.planner(NoWatch);
        let world = self
            .plant
            .run_with(options, &mut planner, &mut ledger)
            .unwrap();
        ledger.check(&world).unwrap();
        usize::from(twice.values().any(|more| *more > decimal("0.0001")))
    }
}

fn late_events() -> Events {
    Events {
        late_purchases: Some(LateVariant {
            percent: units(50),
            days: Range::normal(units(1), units(9)),
        }),
        run_time_pct: Some(Range::normal(units(-30), units(200))),
        station_stops: Some(StopVariant {
            mean_open_hours: units(60),
            repair_hours: Range::normal(units(5), units(90)),
        }),
        ..Events::default()
    }
}

const PLANTS: u64 = 40;

#[test]
fn each_smaller_order_has_its_own_lost_unit_below_it() {
    for (kind, name) in KINDS.iter().zip(["whole", "two lines", "kilograms"]) {
        let (mut given, mut ended, mut lost, mut twice) = (units(0), 0, 0, [0; 2]);
        for seed in 0..PLANTS {
            let forest = forest(seed, *kind);
            // Half of the plants also have late goods and slow work.
            let others = if seed % 2 == 0 {
                Events::default()
            } else {
                late_events()
            };
            let events = forest.events(true, &others);
            for short_production in [false, true] {
                let options = Options {
                    short_production,
                    events: Some(&events),
                    ..forest.options
                };
                let run = forest.plant.run(&options);
                let name = format!("{name} {seed} {short_production}");
                twice[usize::from(short_production)] += forest.check_end(&run, &options, &name);
                let units = forest.check_reasons(&run, &name);
                if short_production {
                    given += units;
                    ended += canceled(&run);
                    lost += run.log.scrapped.len();
                } else {
                    assert_eq!((units, canceled(&run)), (Decimal::ZERO, 0), "{name}");
                }
            }
        }
        println!("{name}: {given} units given up, {ended} orders ended, {lost} losses");
        println!("{twice:?} runs in which MRP orders more than it needs");
        assert!(twice.iter().sum::<usize>() <= 3, "{twice:?}");
        assert!(given > units(100) && ended > 5 && lost > 50);
    }
}

#[test]
fn late_goods_alone_change_no_order() {
    let mut several = 0;
    for kind in KINDS {
        for seed in 0..PLANTS {
            let forest = forest(seed, kind);
            let events = forest.events(false, &late_events());
            let options = Options {
                events: Some(&events),
                ..forest.options
            };
            let [short, wait] = both(&forest.plant, &options);
            assert_eq!(short.log, wait.log, "{kind:?} {seed}");
            assert_eq!(short.world, wait.world, "{kind:?} {seed}");
            assert_eq!((short.log.reduced.len(), short.log.scrapped.len()), (0, 0));
            forest.check_end(&short, &options, &format!("{kind:?} {seed}"));
            // Two released orders of one item at the same time.
            for plan in &short.plans {
                let mut open = BTreeSet::new();
                let rows = plan.input.supplies.iter();
                several += rows.filter(|row| !open.insert(&row.node)).count();
            }
        }
    }
    println!("{several} times a second open order of one item");
    assert!(several > 500);
}

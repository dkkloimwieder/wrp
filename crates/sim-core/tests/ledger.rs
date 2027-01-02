//! Values of goods and jobs, with the numbers of a calculation by hand.
//!
//! Rates are 30 for labor and 50 for overhead. P costs 4.00.
//! A needs 1.632 P at 80 % component yield, setup 0.5 h, 20 units an hour,
//! standard lot 10, yield 95 %. B needs 1 A and 3 P. Its first source has
//! setup 1 h, 10 units an hour, standard lot 5 and yield 90 %. The second one
//! makes 8 units an hour with yield 80 %. At the second site, A is bought
//! for 18.50, and the first site can also send it.

mod ledger_support;

use ledger_support::{Catalog, Factory, HOUR, Work, assert_near, assert_six, chart_plan, d, key};
use mrp_core::fixture::day;
use mrp_core::{ExtKey, PoolNodeKey};
use proptest::{collection::vec, proptest};
use rust_decimal::Decimal;
use sim_core::basis::CostBasis;
use sim_core::calendar::SimClock;
use sim_core::charts::{Charts, SiteDayValues};
use sim_core::fixture::{DAY_S, purchase, sale};
use sim_core::ids::{PurchaseId, SupplyKey};
use sim_core::input::Case;
use sim_core::ledger::{ItemSums, ItemTotals, Ledger, TrialResult};
use sim_core::result::{CaseTrials, SimulationResult, validate};
use sim_core::world::{OpenSale, Opening, World};

struct Example {
    basis: CostBasis,
    clock: SimClock,
    p: PoolNodeKey,
    a: PoolNodeKey,
    b: PoolNodeKey,
    a_west: PoolNodeKey,
    buy_p: ExtKey,
    make_a: ExtKey,
    first_b: ExtKey,
    second_b: ExtKey,
    send_a: ExtKey,
}

fn example() -> Example {
    example_for(0, 10)
}

fn example_for(warm_up_days: u32, days: u32) -> Example {
    let mut c = Catalog::new();
    c.center("W", "30", "50", Vec::new());
    let p = c.plan.item("P");
    let buy_p = c.plan.buy(&p, 1);
    c.price(&p, "4.00");
    let [a, b] = ["A", "B"].map(|name| c.plan.item(name));
    let make_a = c.made(
        &a,
        &[(&p, "1.632", "80")],
        &[("W", "0.5", "20")],
        "10",
        "95",
        1,
    );
    let parts = [(&a, "1", "100"), (&p, "3", "100")];
    let first_b = c.made(&b, &parts, &[("W", "1", "10")], "5", "90", 1);
    let second_b = c.made(&b, &parts, &[("W", "1", "8")], "5", "80", 2);
    let calendar = c.plan.calendar(127);
    let west = c.plan.site(&calendar);
    let a_west = c.plan.item_at("A", &west);
    c.plan.buy(&a_west, 1);
    c.price(&a_west, "18.50");
    let send_a = c.plan.transfer(&a_west, &c.site.clone(), 1);
    c.change(&send_a, |s| s.priority = 2);
    let (basis, clock) = c.basis(warm_up_days, days);
    Example {
        basis,
        clock,
        p,
        a,
        b,
        a_west,
        buy_p,
        make_a,
        first_b,
        second_b,
        send_a,
    }
}

impl Example {
    fn factory(&self, sales: Vec<OpenSale>) -> Factory<'_> {
        let stock = [(&self.a, "10"), (&self.p, "150")];
        Factory::new(&self.basis, &stock, Vec::new(), sales, &["W"])
    }

    /// Runs one of the four jobs of the table.
    fn job(&self, factory: &mut Factory<'_>, number: usize) {
        let (a, p) = (&self.a, &self.p);
        let hours = |text: &str| u64::try_from(d(text) * d("3600")).unwrap_or_default();
        let (item, source, started, good, parts, setup, run) = match number {
            1 => (
                a,
                &self.make_a,
                "20",
                "18",
                vec![(p, "40.8", "41")],
                "0.55",
                "1.1",
            ),
            2 => {
                let parts = vec![(a, "10", "10"), (p, "30", "31")];
                (&self.b, &self.first_b, "10", "9", parts, "1", "1.05")
            }
            3 => {
                let parts = vec![(a, "10", "10"), (p, "30", "30")];
                (&self.b, &self.second_b, "10", "7", parts, "1", "1.25")
            }
            _ => (
                a,
                &self.make_a,
                "4",
                "0",
                vec![(p, "8.16", "8.16")],
                "0.5",
                "0.2",
            ),
        };
        let work = Work {
            item,
            source,
            started,
            parts: &parts,
            operations: &[("W", hours(setup), hours(run))],
        };
        factory.make(&work, good);
    }

    /// Runs the first jobs of the table.
    fn jobs(&self, count: usize) -> TrialResult {
        let mut factory = self.factory(Vec::new());
        for number in 1..=count {
            self.job(&mut factory, number);
        }
        factory.finish(&self.clock)
    }

    fn standard(&self, item: &PoolNodeKey) -> Decimal {
        let trial = self.jobs(4);
        let rows = trial.items.costs(&self.basis, Case::default());
        let row = rows.into_iter().find(|row| row.item_id == item.item_id);
        row.map(|row| row.standard_cost).unwrap_or_default()
    }
}

/// Zero for an item that the trial did not supply.
fn totals_of(trial: &TrialResult, basis: &CostBasis, node: &PoolNodeKey) -> ItemTotals {
    trial.items.get(basis, node).copied().unwrap_or_default()
}

fn causes(row: &ItemTotals) -> [Decimal; 6] {
    let c = &row.causes;
    [
        c.lot_size,
        c.run_time,
        c.material,
        c.scrap,
        c.source,
        c.parts_cost,
    ]
}

#[test]
fn row_31_the_differences_explain_every_job() {
    let example = example();
    let (cost_a, cost_b) = (example.standard(&example.a), example.standard(&example.b));
    assert_six(cost_a, "17.010526", "estimated cost of A");
    assert_six(cost_b, "58.900585", "estimated cost of B");
    // Lot size, run time, material, scrap, source, parts cost, then the five
    // together, all six, job cost with parts at standard, run cost, units at standard.
    let table = [
        [
            "-36",
            "8",
            "0.8",
            "17.010526",
            "0",
            "0",
            "-10.189474",
            "-10.189474",
            "296",
            "296",
            "306.189474",
        ],
        [
            "-80",
            "4",
            "4",
            "0",
            "0",
            "-3.639098",
            "-72",
            "-75.639098",
            "458.105263",
            "454.466165",
            "530.105263",
        ],
        [
            "-80",
            "0",
            "0",
            "68.763158",
            "69.038012",
            "-3.639098",
            "57.801170",
            "54.162072",
            "470.105263",
            "466.466165",
            "412.304094",
        ],
        [
            "24", "0", "0", "64.64", "0", "0", "88.64", "88.64", "88.64", "88.64", "0",
        ],
    ];
    let mut before = example.jobs(0);
    for (number, expected) in (1..).zip(table) {
        let after = example.jobs(number);
        let (item, cost) = if [2, 3].contains(&number) {
            (&example.b, cost_b)
        } else {
            (&example.a, cost_a)
        };
        let [old, new] = [&before, &after].map(|trial| totals_of(trial, &example.basis, item));
        let mut actual: Vec<_> = causes(&new)
            .iter()
            .zip(causes(&old))
            .map(|(new, old)| new - old)
            .collect();
        let five: Decimal = actual[..5].iter().sum();
        let six = five + actual[5];
        let at_standard = after.values.job_cost_at_standard - before.values.job_cost_at_standard;
        let run_cost = new.total_cost - old.total_cost;
        let output = after.values.output_standard_cost - before.values.output_standard_cost;
        assert_near(five, at_standard - output, "the first five");
        assert_near(six, run_cost - (new.units - old.units) * cost, "all six");
        actual.extend([five, six, at_standard, run_cost, output]);
        for (position, (actual, expected)) in actual.iter().zip(expected).enumerate() {
            assert_six(
                *actual,
                expected,
                &format!("job {number}, value {position}"),
            );
        }
        before = after;
    }
}

#[test]
fn row_31_the_plant_total_leaves_out_the_cost_of_lower_levels() {
    let example = example();
    let trial = example.jobs(4);
    let item_costs = trial.items.costs(&example.basis, Case::default());
    let v = trial.values;
    let result = SimulationResult {
        cases: vec![CaseTrials {
            case: Case::default(),
            policy: "base".into(),
            condition: "stored data".into(),
            outcome: Ok(vec![v.clone()]),
            item_changes: Vec::new(),
        }],
        item_costs,
        charts: Charts::default(),
        warnings: Vec::new(),
    };
    // 18 A, then 9 B and 7 B.
    let units = result.item_costs.iter().map(|row| row.units);
    assert_eq!(units.collect::<Vec<_>>(), [d("18"), d("16")]);
    assert_eq!(validate(&result).map_err(|e| e.to_string()), Ok(()));
    for (name, actual, expected) in [
        ("lot size", v.cause_lot_size, "-172"),
        ("run time", v.cause_run_time, "12"),
        ("material", v.cause_material, "4.8"),
        ("scrap", v.cause_scrap, "150.413684"),
        ("source", v.cause_source, "69.038012"),
        ("source of received units", v.cause_source_received, "0"),
        ("job cost", v.job_cost_at_standard, "1312.850526"),
        ("output", v.output_standard_cost, "1248.598830"),
        ("loss", v.loss_value, "88.64"),
    ] {
        assert_six(actual, expected, name);
    }
    let five =
        v.cause_lot_size + v.cause_run_time + v.cause_material + v.cause_scrap + v.cause_source;
    assert_six(five, "64.251696", "the five differences");
    assert_near(
        five,
        v.job_cost_at_standard - v.output_standard_cost,
        "the five differences",
    );
}

#[test]
fn row_31_a_transfer_has_a_source_and_a_parts_difference() {
    let example = example();
    let mut factory = example.factory(Vec::new());
    example.job(&mut factory, 1);
    let id = factory.send(&example.a, &example.a_west, &example.send_a, "6");
    let carried = factory.world.transfers()[&id].value;
    assert_six(carried, "99.879699", "value of the transfer");
    factory.arrive(id);
    factory.release(SupplyKey::Transfer(id));
    let trial = factory.finish(&example.clock);
    let row = totals_of(&trial, &example.basis, &example.a_west);
    assert_eq!((row.units, row.total_cost), (d("6"), carried));
    assert_six(row.causes.source, "-8.936842", "source");
    assert_six(row.causes.parts_cost, "-2.183459", "parts cost");
    let sum: Decimal = causes(&row).iter().sum();
    assert_six(sum, "-11.120301", "both together");
    assert_near(sum, carried - d("111"), "both together");
    // The jobs do not explain this difference.
    assert_eq!(trial.values.cause_source, Decimal::ZERO);
    assert_six(
        trial.values.cause_source_received,
        "-8.936842",
        "received units",
    );
}

#[test]
fn row_30_no_money_is_lost() {
    let example = example();
    let mut factory = example.factory(vec![sale("S", &example.b, 9, 5)]);
    let sum = |factory: &Factory<'_>| {
        let (totals, assets) = (
            factory.ledger.totals(),
            factory.ledger.assets(&factory.world),
        );
        let assets = assets.unwrap_or_default();
        let into = totals.opening + totals.purchased + totals.labor + totals.overhead;
        let goods = assets.stock + assets.wip + assets.transit + assets.processing;
        assert_eq!(into, totals.shipped + goods + totals.losses);
        assets
    };
    // 10 A at 17.0105263158 and 150 P at 4.
    assert_eq!(factory.ledger.totals().opening, d("770.1052631579"));
    for number in 1..=4 {
        example.job(&mut factory, number);
        sum(&factory);
    }
    // 6.45 hours of setup and run.
    assert_eq!(factory.ledger.totals().labor, d("199.5"));
    assert_eq!(factory.ledger.totals().overhead, d("332.5"));
    assert_eq!(factory.ledger.totals().losses, d("88.64"));
    // 9 of 16 units, which cost 454.466165 and 466.466165.
    assert_six(factory.ship(0), "518.024436", "shipped units");
    let goods = factory.buy(&example.p, &example.buy_p, "12.5");
    assert_eq!(factory.ledger.totals().purchased, d("50"));
    assert_eq!(sum(&factory).processing, d("50"));
    factory.release(goods);
    factory.send(&example.a, &example.a_west, &example.send_a, "6");
    let work = Work {
        item: &example.a,
        source: &example.make_a,
        started: "5",
        parts: &[(&example.p, "10.2", "10.2")],
        operations: &[("W", 1800, 900)],
    };
    let job = factory.open_job(&work, "4.75");
    assert_eq!(sum(&factory).wip, d("40.8"));
    let end = factory.start(job, 0, work.operations[0]);
    factory.at(end);
    factory.end(job, 0);
    let assets = sum(&factory);
    // 0.75 hours of work after the parts.
    assert_eq!(assets.wip, d("100.8"));
    assert_six(assets.transit, "99.879699", "goods on their way");
    assert_eq!(assets.processing, Decimal::ZERO);
}

#[test]
fn the_last_units_take_the_whole_value() {
    let mut c = Catalog::new();
    c.center("W", "1", "0", Vec::new());
    let part = c.bought("P", "0");
    let a = c.plan.item("A");
    // One unit takes a third of an hour, so three units are worth 1.
    c.made(
        &a,
        &[(&part, "1", "100")],
        &[("W", "0", "3")],
        "1",
        "100",
        1,
    );
    let (basis, _) = c.basis(0, 10);
    let sales = ["1", "2", "3"].map(|name| sale(name, &a, 1, 0));
    let mut factory = Factory::new(&basis, &[(&a, "3")], Vec::new(), sales.into(), &[]);
    assert_eq!(factory.ledger.totals().opening, Decimal::ONE);
    // Half of the rest is 0.33333333335.
    assert_eq!(factory.ship(0), d("0.3333333333"));
    assert_eq!(factory.ship(1), d("0.3333333334"));
    assert_eq!(factory.ship(2), d("0.3333333333"));
    assert_eq!(factory.ledger.totals().shipped, Decimal::ONE);
    let assets = factory.ledger.assets(&factory.world);
    assert_eq!(assets.map(|assets| assets.stock).ok(), Some(Decimal::ZERO));
}

#[test]
fn row_40_a_lot_without_good_units_is_a_loss() {
    let example = example();
    let mut factory = example.factory(Vec::new());
    example.job(&mut factory, 4);
    assert_eq!(factory.ledger.totals().losses, d("88.64"));
    assert!(factory.world.processing().is_empty());
    let trial = factory.finish(&example.clock);
    assert_eq!(trial.values.loss_value, d("88.64"));
    assert_eq!(trial.values.output_standard_cost, Decimal::ZERO);
    let row = totals_of(&trial, &example.basis, &example.a);
    assert_eq!((row.units, row.total_cost), (Decimal::ZERO, d("88.64")));
    // The scrap contains the planned good units of this job, so its cost must count.
    assert_near(causes(&row).iter().sum(), d("88.64"), "all six");

    let costs = trial.items.costs(&example.basis, Case::default());
    assert_eq!(costs.len(), 1);
    assert_eq!((costs[0].units, costs[0].run_cost), (Decimal::ZERO, None));

    // With another trial, the loss makes the good units more expensive.
    let mut sums = ItemSums::default();
    for items in [trial.items, example.jobs(1).items] {
        assert!(sums.add(&items).is_ok());
    }
    let costs = sums.costs(
        &example.basis,
        Case {
            policy: 2,
            condition: 1,
        },
    );
    assert_eq!(costs.len(), 1);
    let numbers = (costs[0].policy_number, costs[0].condition_number);
    assert_eq!((numbers, costs[0].units), ((3, 2), d("18")));
    // (296 + 88.64) / 18
    assert_eq!(costs[0].run_cost, Some(d("21.368889")));
}

#[test]
fn a_purchase_from_another_source_has_only_a_source_difference() {
    let mut c = Catalog::new();
    c.center("W", "30", "50", Vec::new());
    let p = c.bought("P", "4");
    let a = c.plan.item("A");
    c.made(&a, &[(&p, "2", "100")], &[("W", "0", "20")], "1", "100", 1);
    let buy = c.plan.buy(&a, 1);
    c.price(&a, "15");
    c.change(&buy, |s| s.priority = 2);
    let (basis, clock) = c.basis(0, 10);
    // An open purchase has no source, but it is a purchase too.
    let mut factory = Factory::new(&basis, &[], vec![purchase("1", &a, 2, 1)], Vec::new(), &[]);
    let id = PurchaseId(1);
    let now = sched_core::SchedTime(0);
    let received = factory.ledger.receive_purchase(&mut factory.world, id, now);
    assert_eq!(received.map(|row| row.quantity).ok(), Some(d("2")));
    factory.check();
    factory.buy(&a, &buy, "3");
    let trial = factory.finish(&clock);
    // Making A costs 8 + 4 = 12.
    let row = totals_of(&trial, &basis, &a);
    assert_eq!((row.units, row.total_cost), (d("5"), d("75")));
    assert_eq!(
        causes(&row).map(|n| n.normalize()),
        [0, 0, 0, 0, 15, 0].map(Decimal::from)
    );
    assert_eq!(trial.values.cause_source_received, d("15"));
}

#[test]
fn missing_costs_stop_the_run_before_it_starts() {
    let mut c = Catalog::new();
    let p = c.bought("P", "4");
    let (basis, _) = c.basis(0, 10);
    let unknown = sim_core::fixture::node("X", "site");
    for opening in [
        Opening {
            stock: vec![(unknown.clone(), Decimal::ONE)],
            ..Opening::default()
        },
        Opening {
            purchases: vec![purchase("1", &unknown, 1, 1)],
            ..Opening::default()
        },
    ] {
        let world = World::new(opening);
        let error = world
            .and_then(|world| Ledger::new(&basis, &world).map(|_| ()))
            .err();
        let error = error.map(|e| {
            (
                e.is_invalid_start(),
                e.to_string().contains("item X at site site"),
            )
        });
        assert_eq!(error, Some((true, true)));
    }

    // A made item can have an open purchase. Without a price it has the standard cost.
    let mut c = Catalog::new();
    c.center("W", "30", "50", Vec::new());
    let part = c.bought("P", "4");
    let a = c.plan.item("A");
    c.made(
        &a,
        &[(&part, "2", "100")],
        &[("W", "0", "20")],
        "1",
        "100",
        1,
    );
    let (basis, _) = c.basis(0, 10);
    let mut world = World::new(Opening {
        stock: vec![(p, Decimal::ONE)],
        purchases: vec![purchase("1", &a, 1, 1)],
        ..Opening::default()
    })
    .unwrap();
    let mut ledger = Ledger::new(&basis, &world).unwrap();
    let id = *world.purchases().keys().next().unwrap();
    ledger
        .receive_purchase(&mut world, id, sched_core::SchedTime(0))
        .unwrap();
    assert_eq!(ledger.totals().purchased, d("12"));
}

#[test]
fn a_job_with_another_route_is_refused() {
    let example = example();
    let mut factory = example.factory(Vec::new());
    let work = Work {
        item: &example.a,
        source: &example.make_a,
        started: "1",
        parts: &[],
        operations: &[],
    };
    let job = factory.open_job(&work, "1");
    let error = factory.finish_job(job, "1").err();
    assert!(error.is_some_and(|e| e.is_invalid_plan()));
}

#[test]
fn results_before_the_end_of_the_warm_up_do_not_count() {
    let mut c = Catalog::new();
    c.center("W", "30", "50", Vec::new());
    let p = c.bought("P", "4");
    let a = c.plan.item("A");
    let source = c.made(&a, &[(&p, "1", "100")], &[("W", "0", "1")], "1", "100", 1);
    let (basis, clock) = c.basis(1, 1);
    let mut factory = Factory::new(&basis, &[(&p, "10")], Vec::new(), Vec::new(), &["W"]);
    let run = |factory: &mut Factory<'_>, hours: u64| {
        let work = Work {
            item: &a,
            source: &source,
            started: "1",
            parts: &[(&p, "1", "1")],
            operations: &[("W", 0, hours * 3600)],
        };
        factory.make(&work, "1");
    };
    run(&mut factory, 2);
    // This job crosses the end of the warm-up and counts completely.
    factory.at(23 * HOUR);
    run(&mut factory, 3);
    // This one ends exactly at the end of the run.
    factory.at(47 * HOUR);
    run(&mut factory, 1);
    let trial = factory.finish(&clock);
    let row = totals_of(&trial, &basis, &a);
    assert_eq!((row.units, row.total_cost), (d("2"), d("328")));
    assert_eq!(trial.values.job_cost_at_standard, d("328"));
    // But only the hours of the counted day count.
    assert_eq!(trial.values.run_hours, d("3"));
    assert_eq!(trial.values.work_centers[0].work_center_id, key("W"));
}

#[test]
fn costs_count_at_the_site_on_the_day_of_the_end() {
    let example = example_for(1, 3);
    let sales = vec![
        sale("1", &example.a, 2, 0),
        sale("2", &example.a, 3, 2),
        sale("3", &example.a_west, 1, 2),
        sale("4", &example.a, 1, 3),
    ];
    let mut plan = chart_plan(&example.basis, &example.clock, &sales);
    let stock = [
        (&example.a, "10"),
        (&example.p, "150"),
        (&example.a_west, "5"),
    ];
    let mut factory = Factory::with_charts(
        &example.basis,
        Some(&plan),
        &stock,
        Vec::new(),
        sales,
        &["W"],
    );
    // Job 4 works 0.7 hours and has no good unit. Job 1 works 1.65 hours.
    let loss_s = 2_520;
    // This job ends with the warm-up, so it does not count. The shipment at the same
    // midnight has the date of the first counted day.
    factory.at(DAY_S - loss_s);
    example.job(&mut factory, 4);
    factory.ship(0);
    // Again the job belongs to the day before, and the shipment to the new day.
    factory.at(2 * DAY_S - loss_s);
    example.job(&mut factory, 4);
    factory.ship(2);
    example.job(&mut factory, 1);
    factory.ship(1);
    factory.at(4 * DAY_S - loss_s);
    example.job(&mut factory, 4);
    // No counted day has the midnight at the end of the run.
    factory.ship(3);

    let TrialResult { values, charts, .. } = factory.finish(&example.clock);
    let rows = plan.take_rows(&example.basis).remove(0).site_days;
    let cells = |read: fn(&SiteDayValues) -> Decimal, site: &PoolNodeKey| {
        let days = rows.iter().zip(&charts.site_days);
        let days = days.filter(|(row, _)| row.site_location_id == site.site_location_id);
        days.map(|(_, day)| read(day)).collect::<Vec<_>>()
    };
    // 18 units of 17.010526. The planned yield of 4 units is 3.8, all of them scrap.
    let here = &example.a;
    let output = cells(|day| day.output_standard_cost, here);
    assert_eq!(output, [d("0"), d("306.189474"), d("0")]);
    let cost = cells(|day| day.job_cost_at_standard, here);
    assert_eq!(cost, [d("88.64"), d("296"), d("88.64")]);
    let scrap = cells(|day| day.cause_scrap, here);
    assert_eq!(scrap, [d("64.64"), d("17.010526"), d("64.64")]);
    let shipped = cells(|day| day.shipped_value, here);
    // 2 and 3 units of 17.010526.
    assert_eq!(shipped, [d("34.021053"), d("51.031579"), d("0")]);
    let zero = [Decimal::ZERO; 3];
    let there = &example.a_west;
    assert_eq!(cells(|day| day.output_standard_cost, there), zero);
    assert_eq!(cells(|day| day.job_cost_at_standard, there), zero);
    let shipped = cells(|day| day.shipped_value, there);
    assert_eq!(shipped, [d("0"), d("18.5"), d("0")]);
    let stock = cells(|day| day.stock_value, there);
    assert_eq!(stock, [d("92.5"), d("74"), d("74")]);

    assert_six(values.output_standard_cost, "306.189474", "output");
    assert_six(values.job_cost_at_standard, "473.28", "cost of the jobs");
    assert_six(values.cause_scrap, "146.290526", "scrap");
}

#[test]
fn an_event_at_midnight_counts_in_one_period_only() {
    // The run of day 0, and the run that has day 0 as its warm-up.
    for (warm_up_days, made, received, bought) in [(0, "18", "0", "0"), (1, "0", "6", "5")] {
        let example = example_for(warm_up_days, 1);
        let mut factory = example.factory(Vec::new());
        // The first job takes 1.65 hours.
        factory.at(DAY_S - 5940);
        let id = factory.send(&example.a, &example.a_west, &example.send_a, "6");
        example.job(&mut factory, 1);
        assert_eq!(factory.now, DAY_S);
        factory.arrive(id);
        factory.buy(&example.p, &example.buy_p, "5");
        let trial = factory.finish(&example.clock);
        let units = [&example.a, &example.a_west, &example.p]
            .map(|item| totals_of(&trial, &example.basis, item).units);
        assert_eq!(units, [made, received, bought].map(d));
        let v = trial.values;
        let job_counts = v.job_cost_at_standard > Decimal::ZERO;
        assert_eq!(job_counts, v.run_hours > Decimal::ZERO);
        assert_eq!(v.cause_source_received.is_zero(), received == "0");
    }
}

#[test]
fn a_job_in_the_first_second_of_the_run_counts() {
    let example = example();
    let mut factory = example.factory(Vec::new());
    let work = Work {
        item: &example.a,
        source: &example.make_a,
        started: "1",
        parts: &[(&example.p, "2.04", "2.04")],
        operations: &[("W", 0, 0)],
    };
    factory.make(&work, "1");
    assert_eq!(factory.now, 0);
    let trial = factory.finish(&example.clock);
    assert_eq!(trial.values.job_cost_at_standard, d("8.16"));
}

#[test]
fn an_item_without_a_source_on_the_first_day_costs_as_its_first_later_source() {
    let mut c = Catalog::new();
    c.center("W", "30", "50", Vec::new());
    let p = c.plan.item("P");
    let make = c.made(&p, &[], &[("W", "0", "1")], "1", "100", 1);
    let buy = c.plan.buy(&p, 1);
    c.price(&p, "4");
    c.change(&buy, |s| s.effective_date = Some(day(5)));
    c.change(&make, |s| s.effective_date = Some(day(8)));
    c.last_day = 20;
    let (basis, _) = c.basis(0, 10);
    let factory = Factory::new(&basis, &[(&p, "3")], Vec::new(), Vec::new(), &[]);
    // Both sources start later. The purchase starts first.
    assert_eq!(factory.ledger.totals().opening, d("12"));
}

proptest! {
    /// Buys, makes, sends and scraps with odd quantities. Each step checks every sum.
    #[test]
    fn row_30_random_orders_lose_no_money(steps in vec((0_u8..5, 1_u32..3_000_000), 1..40)) {
        let example = example();
        let mut factory = example.factory(Vec::new());
        let text = |units: Decimal| units.normalize().to_string();
        let stock = |factory: &Factory<'_>, node| factory.world.stock().balance(node).usable();
        for (choice, size) in steps {
            let units = Decimal::new(size.into(), 6);
            match choice {
                0 => {
                    let goods = factory.buy(&example.p, &example.buy_p, &text(units));
                    if size % 3 != 0 {
                        factory.release(goods);
                    }
                }
                1 if stock(&factory, &example.a) >= units => {
                    let id = factory.send(&example.a, &example.a_west, &example.send_a, &text(units));
                    if size % 3 != 0 {
                        factory.arrive(id);
                        factory.release(SupplyKey::Transfer(id));
                    }
                }
                2 | 3 if stock(&factory, &example.p) >= units => {
                    let good = if size % 5 == 0 { "0".into() } else { text(units / d("2") + d("0.000001")) };
                    let good = text(d(&good).round_dp(6));
                    let (started, used) = (text(units), text(units));
                    let work = Work {
                        item: &example.a,
                        source: &example.make_a,
                        started: &started,
                        parts: &[(&example.p, &used, &used)],
                        operations: &[("W", u64::from(size % 7), u64::from(size % 1000))],
                    };
                    factory.make(&work, &good);
                }
                _ if stock(&factory, &example.a) >= units && stock(&factory, &example.p) >= units => {
                    let used = text(units);
                    let work = Work {
                        item: &example.b,
                        source: &example.second_b,
                        started: &used,
                        parts: &[(&example.a, &used, &used), (&example.p, &used, &used)],
                        operations: &[("W", 60, u64::from(size % 1000))],
                    };
                    let job = factory.open_job(&work, "1");
                    if size % 2 == 0 {
                        let end = factory.start(job, 0, work.operations[0]);
                        factory.at(end);
                        factory.end(job, 0);
                    }
                }
                _ => {}
            }
        }
        let trial = factory.finish(&example.clock);
        let costs = trial.items.costs(&example.basis, Case::default());
        for cost in costs {
            let node = sim_core::fixture::node(&cost.item_id.0, &cost.site_location_id.0);
            let row = totals_of(&trial, &example.basis, &node);
            let explained = row.units * cost.standard_cost + causes(&row).iter().sum::<Decimal>();
            assert_near(explained, row.total_cost, "the cost of an item");
        }
    }
}

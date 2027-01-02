//! What lost units cost, with the real engine and the ledger.
//!
//! The names of the tests have the numbers of the list in the design. Debug builds also
//! check after each step that no unit and no money is lost.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use common::random_plant::{DAYS, plant, stress, whole_plant, with_capacity};
use common::{HOUR, Options, Plant, PlantBuilder, units};
use cost_core::{CostInput, Rate};
use mrp_core::{ExtKey, PoolNodeKey, SourceType};
use rust_decimal::Decimal;
use sched_core::{RunDuration, SchedOperation};
use sim_core::basis::CostBasis;
use sim_core::engine::{Loss, Observer, RandomEvents};
use sim_core::fixture::{sale, settings};
use sim_core::ids::{JobId, SupplyKey, TransferId};
use sim_core::input::Case;
use sim_core::ledger::{ItemTotals, Ledger, TrialResult};
use sim_core::planner::NoWatch;
use sim_core::random::Trial;
use sim_core::result::{TrialValues, round_stored};
use sim_core::settings::{Events, Range};
use sim_core::world::{Opening, World};

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

/// An operation on station M1 that makes 10 units in an hour.
fn rate(line_number: i32, setup_s: u64) -> SchedOperation {
    let mut step = common::step(line_number, "M1", setup_s, 0);
    step.run_duration = RunDuration::RatePerHour(units(10));
    step
}

/// What a test changes about the example.
#[derive(Clone, Copy)]
struct Shape {
    /// Units that start for 100 good ones.
    started: i64,
    setup_s: u64,
    /// Hours of the station on each day.
    open_h: i64,
    /// Days before the results count.
    warm_up_days: u32,
    days: u32,
}

const SHAPE: Shape = Shape {
    started: 100,
    setup_s: 0,
    open_h: 24,
    warm_up_days: 0,
    days: 1,
};

/// 100 units of A in two operations. One unit needs 1 P for 4.00 at the first operation and
/// 1 Q for 1.00 at the second one. An hour costs 80, so a unit without setup costs 21.
struct Example {
    plant: Plant,
    basis: CostBasis,
    a: PoolNodeKey,
    days: u32,
}

fn example(shape: Shape) -> Example {
    let mut b = PlantBuilder::new(60);
    let [a, p, q] = ["A", "P", "Q"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, &[(0, shape.open_h * HOUR)], &[]);
    let steps = vec![rate(10, shape.setup_s), rate(20, shape.setup_s)];
    b.make(&a, 1, steps, &[(&p, units(1), 0), (&q, units(1), 1)]);
    b.catalog.buy(&p, 2);
    b.catalog.buy(&q, 2);
    let mut plant = b.build(Opening {
        stock: vec![(p, units(200)), (q, units(200))],
        sales: vec![sale("1", &a, 100, 1)],
        ..Opening::default()
    });
    let mut input = CostInput::default();
    for (item, cost) in [("P", 4), ("Q", 1)] {
        input.unit_costs.insert(ExtKey(item.into()), units(cost));
    }
    let hour = Rate {
        labor: Some(units(30)),
        overhead: Some(units(50)),
    };
    input.rates.insert(ExtKey("M1".into()), hour);
    let makes = plant.catalog.sources.iter_mut();
    for source in makes.filter(|source| source.source_type == SourceType::Make) {
        source.operation_yields = vec![
            units(100),
            (units(10_000) / units(shape.started)).round_dp(6),
        ];
        input.standard_lots.insert(source.id.clone(), units(100));
    }
    let mut settings = settings(shape.days, &["base"]);
    settings.warm_up_days = shape.warm_up_days;
    let basis = plant.costs_from(&settings, input);
    Example {
        plant,
        basis,
        a,
        days: shape.warm_up_days + shape.days,
    }
}

impl Example {
    /// Loses these units of the first job: operation from zero and units.
    fn losing(&self, losses: &[(usize, i64)], events: &Events) -> TrialResult {
        let losses = losses.iter().map(|(operation, lost)| Loss {
            item: format!("number {}", self.a.item_id.0),
            site: format!("number {}", self.a.site_location_id.0),
            job: 1,
            operation: *operation,
            units: units(*lost),
        });
        let trial = Trial { seed: 1, number: 1 };
        let events = RandomEvents::new(trial, events).unwrap();
        let events = events.with_losses(losses.collect());
        let options = Options {
            days: self.days,
            events: Some(&events),
            ..Options::default()
        };
        run(&self.plant, &self.basis, &options).0
    }

    fn totals(&self, trial: &TrialResult) -> ItemTotals {
        trial.items.get(&self.basis, &self.a).copied().unwrap()
    }
}

/// Runs a plant with the ledger of a simulation.
fn run(plant: &Plant, basis: &CostBasis, options: &Options<'_>) -> (TrialResult, World) {
    let prepared = plant.prepare(options);
    let mut planner = prepared.planner(NoWatch);
    let mut ledger = Ledger::new(basis, &plant.world()).unwrap();
    let world = plant.run_with(options, &mut planner, &mut ledger).unwrap();
    ledger.check(&world).unwrap();
    (ledger.finish(&world, &plant.clock).unwrap(), world)
}

/// Lot size, run time, material, scrap, source and parts cost.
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

fn six(numbers: [&str; 6]) -> [Decimal; 6] {
    numbers.map(d)
}

#[test]
fn row_12_the_scrap_costs_only_the_work_and_the_parts_until_the_loss() {
    let example = example(SHAPE);
    let none = Events::default();
    // Parts 400, first operation 800, then 92 units with 92 of Q and 736 of work.
    let trial = example.losing(&[(0, 8)], &none);
    let row = example.totals(&trial);
    assert_eq!((row.units, row.total_cost), (d("92"), d("2028")));
    // The present rule: the good units carry the cost. 92 * 21 = 1932.
    assert_eq!(causes(&row), six(["0", "0", "0", "96", "0", "0"]));
    assert_eq!(trial.values.scrapped_value, Some(d("96")));
    assert_eq!(trial.values.reduced_orders, Some(1));
    assert_eq!(trial.values.loss_value, Decimal::ZERO);

    // At the last operation, a lost unit costs as much as a good one.
    let trial = example.losing(&[(1, 8)], &none);
    let row = example.totals(&trial);
    assert_eq!(causes(&row), six(["0", "0", "0", "168", "0", "0"]));
    assert_eq!(trial.values.scrapped_value, Some(d("168")));

    // 8 units for 12 and 2 units for 21. The order counts once.
    let trial = example.losing(&[(0, 8), (1, 2)], &none);
    let row = example.totals(&trial);
    assert_eq!((row.units, row.total_cost), (d("90"), d("2028")));
    assert_eq!(causes(&row), six(["0", "0", "0", "138", "0", "0"]));
    assert_eq!(trial.values.scrapped_value, Some(d("138")));
    assert_eq!(trial.values.reduced_orders, Some(1));

    let trial = example.losing(&[], &none);
    let row = example.totals(&trial);
    assert_eq!((row.units, row.total_cost), (d("100"), d("2100")));
    assert_eq!(causes(&row), [Decimal::ZERO; 6]);
    assert_eq!(trial.values.scrapped_value, Some(Decimal::ZERO));
    assert_eq!(trial.values.reduced_orders, Some(0));
}

#[test]
fn row_12_a_job_without_units_saves_the_work_that_never_ran() {
    // One hour of setup at each operation. A unit costs 1.60 more.
    let shape = Shape {
        setup_s: 3_600,
        ..SHAPE
    };
    let example = example(shape);
    let trial = example.losing(&[(0, 100)], &Events::default());
    let row = example.totals(&trial);
    // Parts 400, setup 80 and 10 hours for 800. Nothing of Q.
    assert_eq!((row.units, row.total_cost), (d("0"), d("1280")));
    assert_eq!(causes(&row), six(["0", "0", "0", "1280", "0", "0"]));
    // The lost units are also the whole loss of the job.
    assert_eq!(trial.values.scrapped_value, Some(d("1280")));
    assert_eq!(trial.values.loss_value, d("1280"));
    assert_eq!(trial.values.reduced_orders, Some(1));
}

#[test]
fn row_12_the_planned_loss_has_a_value_but_reduces_no_order() {
    // 125 units start for 100 good ones.
    let shape = Shape {
        started: 125,
        ..SHAPE
    };
    let example = example(shape);
    let trial = example.losing(&[(0, 25)], &Events::default());
    assert_eq!(trial.values.scrapped_value, Some(d("300")));
    assert_eq!(trial.values.reduced_orders, Some(0));
    let trial = example.losing(&[(0, 30)], &Events::default());
    assert_eq!(trial.values.scrapped_value, Some(d("360")));
    assert_eq!(trial.values.reduced_orders, Some(1));
}

#[test]
fn row_12_the_use_of_parts_stays_a_difference_of_the_material() {
    let used = |percent| Events {
        variable_consumption_pct: Some(Range::normal(units(percent), units(percent))),
        ..Events::default()
    };
    let mut example = example(SHAPE);
    for line in &mut example.plant.catalog.boms[0].components {
        line.variable_consumption = true;
    }
    // The jobs use 10 percent more: 110 of P and 101.2 of Q for the 92 units.
    let trial = example.losing(&[(0, 8)], &used(10));
    let row = example.totals(&trial);
    assert_eq!(causes(&row), six(["0", "0", "49.2", "96", "0", "0"]));
    // 8 units with 1.1 of P and 8.00 of work.
    assert_eq!(trial.values.scrapped_value, Some(d("99.2")));
    // Without any part, only the work of the lost units has a value. The 8 units that never
    // came to the second operation needed no Q. That is a part of the scrap.
    let trial = example.losing(&[(0, 8)], &used(-100));
    let row = example.totals(&trial);
    assert_eq!(causes(&row), six(["0", "0", "-492", "96", "0", "0"]));
    assert_eq!(trial.values.scrapped_value, Some(d("64")));
}

#[test]
fn row_12_only_a_loss_in_the_counted_days_counts() {
    // The first operation ends on day 0, and the job after it.
    let shape = Shape {
        open_h: 10,
        ..SHAPE
    };
    for (warm_up_days, days, lost, reduced, scrap) in [
        (0, 3, "96", 1, "96"),
        // The job ends in the counted days, but its units were lost before them.
        (1, 2, "0", 0, "96"),
        (0, 1, "96", 1, "0"),
    ] {
        let example = example(Shape {
            warm_up_days,
            days,
            ..shape
        });
        let trial = example.losing(&[(0, 8)], &Events::default());
        let values = trial.values;
        let found = (values.scrapped_value, values.reduced_orders);
        assert_eq!(
            found,
            (Some(d(lost)), Some(reduced)),
            "{warm_up_days}, {days}"
        );
        assert_eq!(values.cause_scrap, d(scrap), "{warm_up_days}, {days}");
    }
}

#[test]
fn row_12_jobs_and_transfers_count_as_orders() {
    let example = example(SHAPE);
    let world = example.plant.world();
    let mut ledger = Ledger::new(&example.basis, &world).unwrap();
    Observer::reduced(&mut ledger, SupplyKey::Job(JobId(1)));
    Observer::reduced(&mut ledger, SupplyKey::Transfer(TransferId(2)));
    let trial = ledger.finish(&world, &example.plant.clock).unwrap();
    assert_eq!(trial.values.reduced_orders, Some(2));
}

/// Checks both sums of the cost differences.
fn check_differences(trial: &TrialResult, basis: &CostBasis) {
    let v = &trial.values;
    let five =
        v.cause_lot_size + v.cause_run_time + v.cause_material + v.cause_scrap + v.cause_source;
    let total = v.job_cost_at_standard - v.output_standard_cost;
    let limit = v.job_cost_at_standard.max(Decimal::ONE) * d("0.000000000001");
    assert!((total - five).abs() <= limit, "{total} is not {five}");
    for cost in trial.items.costs(basis, Case::default()) {
        let node = sim_core::fixture::node(&cost.item_id.0, &cost.site_location_id.0);
        let row = trial.items.get(basis, &node).unwrap();
        let explained = row.units * cost.standard_cost + causes(row).iter().sum::<Decimal>();
        let limit = row.total_cost.max(Decimal::ONE) * d("0.000000000001");
        assert!((explained - row.total_cost).abs() <= limit, "{cost:?}");
    }
}

/// The plants of the balance of the units, with every random event.
#[test]
fn row_30_no_money_is_lost_with_scrap() {
    let mut sum = TrialValues::default();
    let (mut lost, mut reduced) = (Decimal::ZERO, 0);
    for seed in 0..150 {
        let (mut plant, mut options) = if seed % 2 == 0 {
            whole_plant(seed)
        } else {
            plant(seed)
        };
        if seed % 3 == 0 {
            with_capacity(&mut plant);
        }
        let events = RandomEvents::new(Trial { seed, number: 1 }, &stress(&mut plant)).unwrap();
        let basis = plant.costs(&settings(DAYS, &["base"]));
        options.events = Some(&events);
        for short_production in [false, true] {
            options.short_production = short_production;
            // The ledger checks every sum after each step.
            let (trial, _) = run(&plant, &basis, &options);
            check_differences(&trial, &basis);
            let values = trial.values;
            lost += values.scrapped_value.unwrap();
            reduced += values.reduced_orders.unwrap();
            sum.loss_value += values.loss_value;
            if seed < 20 {
                let log = plant.run(&options).log;
                assert!(!log.scrapped.is_empty() || values.scrapped_value == Some(Decimal::ZERO));
                let told = u32::try_from(log.reduced.len()).unwrap();
                assert_eq!(values.reduced_orders, Some(told), "plant {seed}");
            }
        }
    }
    println!(
        "{lost} lost, {reduced} orders, {} without a good unit",
        sum.loss_value
    );
    assert!(lost > units(1_000) && reduced > 100 && sum.loss_value > units(100));
}

/// Without a setup, a planned loss and a random use of parts, the good units cost more only
/// by the value of the lost ones.
#[test]
fn row_30_the_difference_of_the_scrap_is_the_value_of_the_lost_units() {
    let mut compared = 0;
    let mut middle = 0;
    for seed in 0..60 {
        let (mut plant, mut options) = plant(seed);
        for step in plant.schedule.operations.values_mut().flatten() {
            step.base_setup_s = 0;
        }
        let basis = plant.costs(&settings(DAYS, &["base"]));
        // A job with no planned loss needs a posted loss for this comparison.
        let losses = plant
            .catalog
            .sources
            .iter()
            .filter(|s| s.source_type == SourceType::Make)
            .map(|s| Loss {
                item: format!("number {}", s.item_id.0),
                site: format!("number {}", s.site_location_id.0),
                job: 1,
                operation: 0,
                units: Decimal::ONE,
            })
            .collect();
        let events = RandomEvents::new(Trial { seed, number: 1 }, &Events::default())
            .unwrap()
            .with_losses(losses);
        options.events = Some(&events);
        let (trial, world) = run(&plant, &basis, &options);
        // The scrap of an open job counts, but its other costs do not yet.
        let open = |job: &sim_core::world::Job| job.scrapped() > Decimal::ZERO;
        let value = trial.values.scrapped_value.unwrap();
        if world.jobs().values().any(open) || value.is_zero() {
            continue;
        }
        let difference = trial.values.cause_scrap;
        // The fixed time of a small lot has no price for a unit. Whole seconds also differ.
        let limit = trial.values.cause_run_time.abs() + Decimal::ONE;
        assert!(
            (difference - value).abs() <= limit,
            "plant {seed}: {difference}, {value}"
        );
        compared += 1;
        middle += usize::from(round_stored(value) != round_stored(difference));
    }
    println!("{compared} plants, {middle} with a rounded time");
    assert!(compared > 20);
}

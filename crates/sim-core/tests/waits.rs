//! What each operation, transfer and sale of a trial waited for.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use common::random_plant::{all_events, plant, whole_plant, with_capacity};
use common::{HOUR, Options, PlantBuilder, Run, hour, step, units};
use mrp_core::PoolNodeKey;
use rust_decimal::Decimal;
use sched_core::SchedTime;
use sim_core::engine::{Loss, RandomEvents};
use sim_core::fixture::{DAY_S, date, purchase, sale};
use sim_core::ids::{JobId, PurchaseId, SaleId, SupplyKey};
use sim_core::random::Trial;
use sim_core::settings::{Events, LateVariant, Range};
use sim_core::waits::{OperationRecord, WaitReason, Waiting};
use sim_core::world::Opening;

const ALL_DAY: &[(i64, i64)] = &[(0, DAY_S)];

fn random(events: &Events) -> RandomEvents {
    RandomEvents::new(Trial { seed: 1, number: 0 }, events).unwrap()
}

fn late_purchases(days: i64) -> RandomEvents {
    random(&Events {
        late_purchases: Some(LateVariant {
            percent: Decimal::ONE_HUNDRED,
            days: Range::normal(units(days), units(days)),
        }),
        ..Events::default()
    })
}

/// The operations of the only job of an item.
fn operations<'a>(run: &'a Run, node: &PoolNodeKey) -> &'a [OperationRecord] {
    let mut jobs = run.waits.jobs.values().filter(|job| *job.node == *node);
    let job = jobs.next().unwrap();
    assert!(jobs.next().is_none(), "several jobs of {node:?}");
    &job.operations
}

/// One A needs one P. The purchase of P has the promised day 2.
fn one_part(b: &mut PlantBuilder) -> (PoolNodeKey, Opening) {
    let [a, p] = ["A", "P"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, ALL_DAY, &[]);
    b.make(&a, 0, vec![step(10, "M1", 0, 3_600)], &[(&p, units(1), 0)]);
    b.catalog.buy(&p, 9);
    let opening = Opening {
        purchases: vec![purchase("1", &p, 1, 2)],
        sales: vec![sale("1", &a, 1, 1)],
        ..Opening::default()
    };
    (a, opening)
}

#[test]
fn a_job_waits_for_a_late_purchase_and_a_sale_for_the_job() {
    let events = late_purchases(3);
    let mut b = PlantBuilder::new(60);
    let (a, opening) = one_part(&mut b);
    let plant = b.build(opening);
    for release_days in [0, 7] {
        let run = plant.run(&Options {
            release_days,
            events: Some(&events),
            ..Options::default()
        });
        let [row] = operations(&run, &a) else {
            unreachable!("one operation")
        };
        assert_eq!(row.reason(), WaitReason::Part);
        let part = row.part.as_ref().unwrap();
        assert_eq!((&*part.node.item_id.0, part.usable_at), ("P", hour(5, 0)));
        assert_eq!(part.order, Some(SupplyKey::Purchase(PurchaseId(1))));
        assert_eq!((row.open_at, row.started_at), (hour(5, 0), hour(5, 0)));
        let bought = &run.waits.purchases[&PurchaseId(1)];
        assert_eq!((bought.promised_on, bought.arrives_on), (date(2), date(5)));
        assert_eq!(bought.vendor_id.as_ref().unwrap().0, "vendor");
        let job = *run.waits.jobs.keys().next().unwrap();
        let goods = &run.waits.sales[&SaleId(0)];
        assert_eq!(goods.order, Some(SupplyKey::Job(job)));
        assert_eq!(goods.usable_at, hour(5, 1));
        assert!(run.waits.open.is_empty());
    }
}

#[test]
fn work_that_waits_for_its_station_keeps_its_first_time_over_several_plans() {
    for release_days in [0, 7] {
        let mut b = PlantBuilder::new(60);
        let [a, c] = ["A", "C"].map(|name| b.item(name));
        b.station("M1", &a.site_location_id, ALL_DAY, &[]);
        for node in [&a, &c] {
            b.make(node, 0, vec![step(10, "M1", 0, 60 * 3_600)], &[]);
        }
        let plant = b.build(Opening {
            sales: vec![sale("1", &a, 1, 0), sale("2", &c, 1, 0)],
            ..Opening::default()
        });
        let run = plant.run(&Options {
            release_days,
            ..Options::default()
        });
        let first = &operations(&run, &a)[0];
        assert_eq!(first.reason(), WaitReason::ReleaseDate);
        assert_eq!(
            (first.released_at, first.started_at),
            (hour(0, 0), hour(0, 0))
        );
        // The plans of day 1 and day 2 make a new lot of C, but it waits since day 0.
        let second = &operations(&run, &c)[0];
        assert_eq!(second.reason(), WaitReason::Station);
        assert_eq!(second.ready_reason(), WaitReason::ReleaseDate);
        assert_eq!(
            (second.released_at, second.open_at),
            (hour(0, 0), hour(0, 0))
        );
        assert_eq!(second.started_at, hour(2, 12));
    }
}

#[test]
fn a_closed_station_is_no_wait_for_a_station() {
    let mut b = PlantBuilder::new(60);
    let a = b.item("A");
    let site = a.site_location_id.clone();
    b.station("M1", &site, ALL_DAY, &[]);
    b.station("M2", &site, &[(6 * HOUR, 22 * HOUR)], &[]);
    let mut second = step(20, "M2", 0, 3_600);
    second.queue_s = 3_600;
    b.make(&a, 0, vec![step(10, "M1", 0, 2 * 3_600), second], &[]);
    let plant = b.build(Opening {
        sales: vec![sale("1", &a, 1, 0)],
        ..Opening::default()
    });
    let run = plant.run(&Options::default());
    let row = &operations(&run, &a)[1];
    assert_eq!(row.previous_at, Some(hour(0, 3)));
    assert_eq!((row.open_at, row.started_at), (hour(0, 6), hour(0, 6)));
    assert_eq!(row.reason(), WaitReason::PreviousOperation);
}

#[test]
fn a_planned_lot_waits_for_its_release_date() {
    let mut b = PlantBuilder::new(60);
    let a = b.item("A");
    b.station("M1", &a.site_location_id, ALL_DAY, &[]);
    b.make(&a, 2, vec![step(10, "M1", 0, 3_600)], &[]);
    let plant = b.build(Opening {
        sales: vec![sale("1", &a, 1, 5)],
        ..Opening::default()
    });
    let run = plant.run(&Options::default());
    let row = &operations(&run, &a)[0];
    assert_eq!(row.reason(), WaitReason::ReleaseDate);
    assert_eq!((row.released_at, row.started_at), (hour(3, 0), hour(3, 0)));
}

/// Two of 10 units of P are lost, and new ones take 3 days. The next plan makes A real for 8
/// units.
#[test]
fn a_lot_that_runs_without_lost_units_keeps_its_first_time() {
    let events = random(&Events::default()).with_losses(vec![Loss {
        item: "number P".into(),
        site: "number site".into(),
        job: 1,
        operation: 0,
        units: units(2),
    }]);
    let mut b = PlantBuilder::new(60);
    let [a, p] = ["A", "P"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, ALL_DAY, &[]);
    b.station("M2", &a.site_location_id, ALL_DAY, &[]);
    b.make(&p, 3, vec![step(10, "M1", 0, 10 * 3_600)], &[]);
    b.make(&a, 0, vec![step(10, "M2", 0, 3_600)], &[(&p, units(1), 0)]);
    let plant = b.build(Opening {
        sales: vec![sale("1", &a, 10, 0)],
        ..Opening::default()
    });
    // With no release ahead the job waits for the two replacements.
    for (release_days, quantity, ready) in [(0, 10, hour(1, 10)), (1, 8, hour(0, 10))] {
        let run = plant.run(&Options {
            release_days,
            events: Some(&events),
            short_production: true,
            ..Options::default()
        });
        let job = run.waits.jobs.values().find(|job| *job.node == a).unwrap();
        let row = &job.operations[0];
        let part = row.part.as_ref().unwrap();
        assert_eq!((row.units, part.usable_at), (units(quantity), ready));
        assert_eq!((row.released_at, row.started_at), (hour(0, 0), ready));
        assert_eq!(row.ready_reason(), WaitReason::Part);
    }
}

#[test]
fn a_need_takes_the_units_that_older_needs_leave() {
    let mut b = PlantBuilder::new(60);
    let [x, y, z, p] = ["X", "Y", "Z", "P"].map(|name| b.item(name));
    for name in ["M1", "M2"] {
        b.station(name, &x.site_location_id, ALL_DAY, &[]);
    }
    b.make(&x, 0, vec![step(10, "M1", 0, 3_600)], &[(&p, units(8), 0)]);
    b.make(&y, 0, vec![step(10, "M2", 0, 3_600)], &[(&p, units(5), 0)]);
    b.make(&z, 0, vec![step(10, "M2", 0, 6 * 24 * 3_600)], &[]);
    b.catalog.buy(&p, 9);
    // Y is due before X and owns 5 of the 10 old units. Its station works on Z until day 6.
    let plant = b.build(Opening {
        stock: vec![(p.clone(), units(10))],
        purchases: vec![purchase("1", &p, 3, 4)],
        sales: vec![
            sale("0", &z, 1, 0),
            sale("1", &y, 1, 1),
            sale("2", &x, 1, 2),
        ],
        ..Opening::default()
    });
    let run = plant.run(&Options {
        release_days: 7,
        ..Options::default()
    });
    let row = &operations(&run, &x)[0];
    let part = row.part.as_ref().unwrap();
    assert_eq!(row.started_at, hour(4, 0));
    assert_eq!(part.order, Some(SupplyKey::Purchase(PurchaseId(1))));
    assert_eq!(part.usable_at, hour(4, 0));
    // The old units stay with Y.
    let row = &operations(&run, &y)[0];
    assert_eq!(
        (row.started_at, row.reason()),
        (hour(6, 0), WaitReason::Station)
    );
    let part = row.part.as_ref().unwrap();
    assert_eq!((part.order, part.usable_at), (None, hour(0, 0)));
}

#[test]
fn a_transfer_waits_for_its_goods() {
    let events = late_purchases(3);
    let mut b = PlantBuilder::new(60);
    let p = b.item("P");
    let origin = b.site(&[], 0);
    let there = b.catalog.item_at("P", &origin);
    b.catalog.transfer(&p, &origin, 2);
    b.catalog.buy(&there, 9);
    let plant = b.build(Opening {
        purchases: vec![purchase("1", &there, 1, 1)],
        sales: vec![sale("1", &p, 1, 3)],
        ..Opening::default()
    });
    let run = plant.run(&Options {
        events: Some(&events),
        ..Options::default()
    });
    let (id, row) = run.waits.transfers.iter().next().unwrap();
    let goods = row.goods.as_ref().unwrap();
    assert_eq!(goods.order, Some(SupplyKey::Purchase(PurchaseId(1))));
    assert_eq!((goods.usable_at, row.departed_at), (hour(4, 0), hour(4, 0)));
    assert_eq!((row.promised_at, row.arrives_at), (hour(6, 0), hour(6, 0)));
    assert_eq!(row.origin_site_location_id, origin);
    let goods = &run.waits.sales[&SaleId(0)];
    assert_eq!(goods.order, Some(SupplyKey::Transfer(*id)));
}

#[test]
fn a_record_has_the_end_without_random_events() {
    let events = random(&Events {
        run_time_pct: Some(Range::normal(units(100), units(100))),
        ..Events::default()
    });
    let mut b = PlantBuilder::new(60);
    let (a, opening) = one_part(&mut b);
    let run = b.build(opening).run(&Options {
        events: Some(&events),
        ..Options::default()
    });
    let row = &operations(&run, &a)[0];
    assert_eq!(row.normal_end_at, hour(2, 1));
    assert_eq!(row.end_without_stop_at, hour(2, 2));
    assert_eq!(row.ended_at, Some(hour(2, 2)));
}

#[test]
fn open_work_shows_what_it_waits_for_at_the_end() {
    let events = late_purchases(30);
    let mut b = PlantBuilder::new(60);
    let (_, opening) = one_part(&mut b);
    let run = b.build(opening).run(&Options {
        release_days: 7,
        events: Some(&events),
        ..Options::default()
    });
    let job = *run.world.jobs().keys().next().unwrap();
    let open = |waiting| {
        let row = &run.waits.open[&waiting];
        let part = row.part.as_ref().unwrap();
        (row.reason, part.item_id.0.clone(), row.order)
    };
    let bought = SupplyKey::Purchase(PurchaseId(1));
    assert_eq!(
        open(Waiting::Job(job)),
        (WaitReason::Part, "P".into(), Some(bought))
    );
    assert_eq!(
        open(Waiting::Sale(SaleId(0))),
        (WaitReason::Part, "A".into(), Some(SupplyKey::Job(job)))
    );
    assert_eq!(run.waits.open.len(), 2);
}

/// Follows the last parts from one order to the first one. Each step goes back in time.
fn first_order(run: &Run, mut order: Option<SupplyKey>, mut at: SchedTime) -> usize {
    let mut steps = 0;
    while let Some(known) = order {
        steps += 1;
        let goods = match known {
            SupplyKey::Purchase(id) => {
                assert!(run.waits.purchases.contains_key(&id));
                return steps;
            }
            SupplyKey::Transfer(id) => run.waits.transfers[&id].goods.clone(),
            SupplyKey::Job(id) => {
                let rows = run.waits.jobs[&id].operations.iter();
                rows.rev().find_map(|row| row.part.clone())
            }
            SupplyKey::Planned(_) => unreachable!("a planned order brings nothing"),
        };
        let Some(goods) = goods else { return steps };
        assert!(goods.usable_at <= at);
        (order, at) = (goods.order, goods.usable_at);
    }
    steps
}

#[test]
fn every_start_in_random_plants_has_its_record() {
    // Debug builds also compare the orders behind the stock with the stock after each pass.
    let mut reasons = [0; 4];
    let (mut levels, mut slower) = (0, 0);
    for seed in 0..60 {
        for of_seed in [plant, whole_plant] {
            let (mut plant, mut options) = of_seed(seed);
            if seed % 2 == 0 {
                with_capacity(&mut plant);
            }
            let events = RandomEvents::new(Trial { seed, number: 1 }, &all_events()).unwrap();
            options.events = Some(&events);
            options.short_production = seed % 3 == 0;
            let run = plant.run(&options);
            for started in &run.log.started {
                let rows = &run.waits.jobs[&started.job].operations;
                let row = rows.iter().find(|row| row.operation == started.operation);
                let row = row.unwrap();
                assert_eq!(
                    (row.started_at, &row.station),
                    (started.at, &started.run.station)
                );
                assert_eq!(row.ended_at, started.ended_at);
                assert_eq!(row.end_without_stop_at, started.end_at);
                assert!(row.previous_at.is_none_or(|at| at <= row.open_at));
                assert!(row.released_at <= row.open_at && row.open_at <= row.started_at);
                let part = row.part.as_ref();
                assert!(part.is_none_or(|part| part.usable_at <= row.open_at));
                assert_eq!(row.previous_at.is_some(), row.operation > 0);
                slower += usize::from(row.end_without_stop_at > row.normal_end_at);
                reasons[match row.reason() {
                    WaitReason::Part => 0,
                    WaitReason::PreviousOperation => 1,
                    WaitReason::Station => 2,
                    WaitReason::ReleaseDate => 3,
                }] += 1;
            }
            for (at, id, _) in &run.log.dispatched {
                let row = &run.waits.transfers[id];
                assert_eq!(row.departed_at, *at);
                assert!(row.goods.as_ref().unwrap().usable_at <= *at);
            }
            for (index, sale) in run.world.sales().iter().enumerate() {
                let goods = run.waits.sales.get(&SaleId(index));
                assert_eq!(goods.is_some(), sale.shipped_at.is_some());
                if let (Some(goods), Some(at)) = (goods, sale.shipped_at) {
                    assert!(goods.usable_at <= at);
                    levels = levels.max(first_order(&run, goods.order, goods.usable_at));
                }
            }
            for id in run.world.jobs().keys() {
                let waits = run.waits.open.contains_key(&Waiting::Job(JobId(id.0)));
                let row = &run.world.jobs()[id].operations;
                let last = row.last().unwrap();
                assert!(waits || last.status != sim_core::world::OperationStatus::Waiting);
            }
        }
    }
    assert!(reasons.iter().all(|count| *count > 20), "{reasons:?}");
    assert!(levels > 2 && slower > 100, "{levels} {slower}");
}

//! A plan on each day against one plan for the whole run.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use std::collections::BTreeMap;

use common::{HOUR, Options, Plant, PlantBuilder, Run, step, units};
use mrp_core::{CapacityDay, CapacityInput, CapacityOperation, ExtKey, WorkCenterCapacity};
use sim_core::fixture::{DAY_S, date, sale};
use sim_core::world::Opening;

const DAYS: u32 = 34;
/// Hours for one lot of each item: pump, motor, valve and seat.
const HOURS: [u64; 4] = [8, 6, 5, 3];

/// Two products on one station with these open hours on each day.
///
/// A pump needs a motor and a valve needs a seat. Each sale is for one unit.
/// `needs` holds the need dates of the pumps and of the valves.
fn plant(open_hours: i64, needs: [&[u32]; 2]) -> Plant {
    let mut b = PlantBuilder::new(90);
    let [pump, motor, valve, seat, steel] =
        ["pump", "motor", "valve", "seat", "steel"].map(|name| b.item(name));
    let open = [(6 * HOUR, (6 + open_hours) * HOUR)];
    b.station("M1", &pump.site_location_id, &open, &[]);
    let parts = [&motor, &steel, &seat, &steel];
    for ((item, part), hours) in [&pump, &motor, &valve, &seat].iter().zip(parts).zip(HOURS) {
        let work = vec![step(10, "M1", 0, hours * 3_600)];
        b.make(item, 1, work, &[(part, units(1), 0)]);
    }
    b.catalog.buy(&steel, 2);
    let mut sales = Vec::new();
    for (item, days) in [&pump, &valve].iter().zip(needs) {
        for day in days {
            sales.push(sale(&format!("{} {day:02}", item.item_id.0), item, 1, *day));
        }
    }
    let mut plant = b.build(Opening {
        stock: vec![(steel, units(5))],
        sales,
        ..Opening::default()
    });
    let hours = CapacityDay {
        station_s: open_hours * HOUR,
        bucket_s: open_hours * HOUR,
    };
    let center = WorkCenterCapacity {
        number: "M1".into(),
        unlimited: false,
        weekly: [hours; 7],
        dates: BTreeMap::new(),
    };
    let boms = plant.catalog.boms.iter().zip(HOURS);
    let routes = boms.map(|(revision, hours)| {
        let operation = CapacityOperation {
            bom_operation_id: ExtKey(format!("op {}", revision.id.0)),
            work_center_id: ExtKey("M1".into()),
            // One unit takes one hour.
            setup_s: units(i64::try_from(hours - 1).unwrap() * HOUR),
            run_rate: units(1),
        };
        (revision.id.clone(), vec![operation])
    });
    plant.catalog.capacity = Some(CapacityInput {
        work_centers: BTreeMap::from([(ExtKey("M1".into()), center)]),
        routes: routes.collect(),
        ..CapacityInput::default()
    });
    plant
}

fn run(plant: &Plant, replan_days: u32) -> Run {
    plant.run(&Options {
        days: DAYS,
        replan_days,
        ..Options::default()
    })
}

/// Days by which each sale misses its need date. A sale in time has zero.
fn days_late(run: &Run) -> Vec<Option<i64>> {
    let sales = run.world.sales().iter();
    sales
        .map(|sale| {
            let need = sale.order.need_date - date(0);
            let shipped = sale.shipped_at?;
            Some((shipped.0.div_euclid(DAY_S) - need.num_days()).max(0))
        })
        .collect()
}

#[test]
fn a_daily_plan_ships_each_line_in_time_that_one_plan_ships_in_time() {
    // 22 hours of work for each two days with 32 open hours.
    let days: Vec<u32> = (6..30).step_by(2).collect();
    let plant = plant(16, [&days, &days]);
    let once = days_late(&run(&plant, DAYS));
    let daily = days_late(&run(&plant, 1));
    assert_eq!(once.iter().filter(|days| **days == Some(0)).count(), 24);
    assert_eq!(daily, once);
}

#[test]
fn a_chain_that_starts_too_late_does_not_stop_the_daily_plans() {
    // The first pump and the first valve were due before their parts can be there.
    // Each lot fills most of a day, so a pump and its motor never share one.
    let days: Vec<u32> = (10..30).step_by(6).collect();
    let late: Vec<u32> = [&[1], &days[..]].concat();
    let plant = plant(8, [&late, &late]);
    let once = days_late(&run(&plant, DAYS));
    let daily = days_late(&run(&plant, 1));
    assert!(
        daily.iter().all(|days| days.is_some_and(|days| days < 5)),
        "{daily:?}"
    );
    for (one, each) in once.iter().zip(&daily) {
        assert!(*one != Some(0) || *each == Some(0), "{once:?} {daily:?}");
    }
}

//! Random plants with two sites, three stations and three levels.

use mrp_core::{
    CapacityDay, CapacityInput, CapacityOperation, ExtKey, SourceType, WorkCenterCapacity,
};
use rust_decimal::Decimal;
use sched_core::material::MaterialScope;
use sched_core::{ResourceSelector, RunDuration};
use sim_core::fixture::{DAY_S, date, purchase, sale};
use sim_core::random::Generator;
use sim_core::settings::{
    EventVariants, Events, LateVariant, OutageVariant, Range, ReleasedWorkDates, StopVariant,
};
use sim_core::world::Opening;

use super::{HOUR, Options, Plant, PlantBuilder, step, units};

/// Days of each run.
pub const DAYS: u32 = 12;

/// Days of the clock. Every order must fit into the shifts until its end.
///
/// An order that is too long is an error of the run and not a case for the
/// tests of the balances. No plan can need more than 4,300 units of one item:
/// 18 units of sales for each item and site, at most 3.4 parts in a unit and 20 percent
/// more parts by random use, through three levels. A unit takes at most
/// 12,000 seconds and the shortest shift has 28,800 seconds, so 1,792 open days are enough.
/// The rest is for closed days and for the days before the last plan.
pub const CLOCK_DAYS: u32 = 1_900;

struct Choices(Generator);

impl Choices {
    fn below(&mut self, limit: u32) -> u32 {
        u32::try_from(self.0.next_u64() % u64::from(limit)).unwrap()
    }

    fn one_in(&mut self, limit: u32) -> bool {
        self.below(limit) == 0
    }

    fn some_days(&mut self) -> Vec<u32> {
        (0..70).filter(|_| self.one_in(5)).collect()
    }

    fn hours(&mut self, limit: u32) -> i64 {
        i64::from(self.below(limit)) * HOUR
    }
}

/// Two sites, three stations and three levels. Everything else is random.
pub fn plant(seed: u64) -> (Plant, Options<'static>) {
    let mut c = Choices(Generator::new(seed));
    // The clock moves on some day in half of the cases.
    let change = [None, None, Some(1), Some(-1)][c.below(4) as usize];
    let change = change.map(|step| (1 + c.below(8), step));
    let mut b = PlantBuilder::with_clock_change(CLOCK_DAYS, change);
    let (closed, cutoff) = (c.some_days(), c.hours(20));
    b.first_site(&closed, cutoff);
    let west = b.item("A").site_location_id;
    let (closed, cutoff) = (c.some_days(), c.hours(20));
    let east = b.site(&closed, cutoff);
    let shifts: [&[(i64, i64)]; 4] = [
        &[(0, DAY_S)],
        &[(6 * HOUR, 14 * HOUR)],
        &[(7 * HOUR, 11 * HOUR), (12 * HOUR, 18 * HOUR)],
        // A night shift touches the next day without a gap.
        &[(0, 5 * HOUR), (20 * HOUR, 26 * HOUR)],
    ];
    for name in ["M1", "M2", "M3"] {
        let shift = shifts[c.below(4) as usize];
        let closed = if c.one_in(2) {
            c.some_days()
        } else {
            Vec::new()
        };
        b.station(name, &west, shift, &closed);
    }

    let mut parts = Vec::new();
    for name in ["P", "Q"] {
        let here = b.item(name);
        let there = b.catalog.item_at(name, &east);
        if c.one_in(2) {
            b.catalog.transfer(&here, &east, c.below(4));
        } else {
            b.catalog.buy(&here, c.below(5));
        }
        b.catalog.buy(&there, c.below(4));
        parts.push(here);
    }
    let mut made = parts.clone();
    let mut goods = Vec::new();
    for name in ["A", "B", "C", "D"] {
        let node = if name == "A" {
            sim_core::fixture::node("A", "site")
        } else {
            b.item(name)
        };
        let count = 1 + c.below(3);
        let steps = (0..count)
            .map(|index| {
                let station = ["M1", "M2", "M3"][c.below(3) as usize];
                let mut row = step(10 * (1 + i32::try_from(index).unwrap()), station, 0, 0);
                // Some operations have no work and some have odd seconds.
                if !c.one_in(5) {
                    row.base_setup_s = u64::from(c.below(3)) * 1_801;
                    row.run_duration =
                        RunDuration::RatePerHour(Decimal::new(i64::from(3 + c.below(60)), 1));
                }
                row.queue_s = u64::from(c.below(3)) * 1_800;
                row.move_s = u64::from(c.below(3)) * 1_800;
                row.wait_s = u64::from(c.below(2)) * 7_200;
                row.setup_interruptible = c.one_in(2);
                row.run_interruptible = !c.one_in(4);
                if !row.run_interruptible
                    && let RunDuration::RatePerHour(rate) = row.run_duration
                {
                    // A lot that fits no shift is an error, so every lot takes the
                    // time of one unit. That is at most 12,000 seconds.
                    let seconds = (units(HOUR) / rate).trunc();
                    row.run_duration = RunDuration::FixedSeconds(seconds.try_into().unwrap());
                }
                row
            })
            .collect();
        let mut lines = Vec::new();
        for part in &made {
            if c.one_in(2) {
                let quantity = Decimal::new(i64::from(5 + c.below(30)), 1);
                lines.push((part, quantity, c.below(count) as usize));
            }
        }
        b.make(&node, c.below(3), steps, &lines);
        made.push(node.clone());
        goods.push(node);
    }
    // One finished item goes to the other site.
    let far = b.catalog.item_at("D", &east);
    b.catalog.transfer(&far, &west, c.below(3));
    goods.push(far);
    for node in goods.iter().chain(&parts) {
        b.processing(node, c.below(3));
    }

    let mut opening = Opening::default();
    for (index, node) in goods.iter().chain(&parts).enumerate() {
        if c.one_in(2) {
            opening
                .stock
                .push((node.clone(), units(i64::from(c.below(12)))));
        }
        for number in 0..c.below(4) {
            let key = format!("{index}{number}");
            let day = c.below(DAYS + 6);
            let mut row = sale(&key, node, units(i64::from(1 + c.below(6))), day);
            row.priority = i32::try_from(c.below(2)).unwrap();
            opening.sales.push(row);
        }
    }
    for (number, node) in parts.iter().enumerate() {
        if c.one_in(2) {
            let quantity = units(i64::from(1 + c.below(9)));
            opening
                .purchases
                .push(purchase(&number.to_string(), node, quantity, c.below(5)));
        }
    }
    let replan_days = 1 + c.below(4);
    let options = Options {
        supply_links: Default::default(),
        days: DAYS,
        replan_days,
        scope: [MaterialScope::Operation, MaterialScope::Order][c.below(2) as usize],
        max_days_early: [0, 2, -1][c.below(3) as usize],
        // These are the last choices, so the plants stay the same.
        schedule_days: Some(1 + c.below(replan_days)),
        release_days: [0, replan_days, 7][c.below(3) as usize],
        work_dates: [ReleasedWorkDates::Planned, ReleasedWorkDates::Schedule][c.below(2) as usize],
        events: None,
        short_production: false,
    };
    let mut plant = b.build(opening);
    for line in plant
        .catalog
        .boms
        .iter_mut()
        .flat_map(|bom| &mut bom.components)
    {
        line.variable_consumption = true;
    }
    (plant, options)
}

/// Use enough real losses to exercise short production in small samples.
pub fn stress(plant: &mut Plant) -> Events {
    for source in &mut plant.catalog.sources {
        if source.source_type == SourceType::Make {
            let count = source
                .bom_revision_id
                .as_ref()
                .and_then(|id| plant.routes.operations.get(id))
                .copied()
                .unwrap_or(1);
            source.operation_yields = vec![units(100); count.saturating_sub(1)];
            source.operation_yields.push(units(80));
        }
    }
    Events {
        random_scrap_pct: Some(Range::normal(units(50), units(250))),
        ..all_events()
    }
}

/// The plant of a seed with losses, limits for each order and whole units.
///
/// Only Q is in kilograms. Each sale has one unit, because the losses need more units of each
/// part. A small lot can have only half of its units as good ones, so the count of [CLOCK_DAYS]
/// is no limit here. Use fixed seeds: a run whose orders do not fit into the clock fails.
pub fn whole_plant(seed: u64) -> (Plant, Options<'static>) {
    let (mut plant, options) = plant(seed);
    // Another generator, so the plant stays the one of the seed.
    let mut c = Choices(Generator::new(!seed));
    for item in ["A", "B", "C", "D", "P"] {
        plant.make_whole(&ExtKey(item.into()));
    }
    for source in &mut plant.catalog.sources {
        if source.source_type == SourceType::Make {
            let steps = source
                .bom_revision_id
                .as_ref()
                .and_then(|id| plant.routes.operations.get(id))
                .copied()
                .unwrap_or(1);
            source.operation_yields = vec![units(100); steps.saturating_sub(1)];
            source
                .operation_yields
                .push(units([100, 99, 95, 80][c.below(4) as usize]));
        }
        source.max_order_qty = [None, Some(5), Some(20)][c.below(3) as usize].map(units);
        source.order_multiple = c.one_in(2).then(|| units(3));
    }
    for line in plant
        .catalog
        .boms
        .iter_mut()
        .flat_map(|bom| &mut bom.components)
    {
        line.component_yield_pct = Decimal::new(
            [100_000_000, 98_039_216, 90_909_091][c.below(3) as usize],
            6,
        );
    }
    for sale in &mut plant.opening.sales {
        sale.quantity = units(1);
    }
    (plant, options)
}

/// Lets MRP plan with the open hours of the stations. Each station is a work center.
pub fn with_capacity(plant: &mut Plant) {
    let days = &plant.schedule.local_days;
    let calendars = plant.schedule.calendars.iter();
    let work_centers = calendars.map(|calendar| {
        let mut open = vec![0; days.len()];
        for shift in &calendar.intervals {
            // A night shift belongs to two days.
            let first = days.partition_point(|day| day.end_at <= shift.start_at);
            for (day, seconds) in days.iter().zip(&mut open).skip(first) {
                if day.start_at >= shift.end_at {
                    break;
                }
                *seconds += shift.end_at.min(day.end_at).0 - shift.start_at.max(day.start_at).0;
            }
        }
        let hours = |seconds| CapacityDay {
            station_s: seconds,
            bucket_s: seconds,
        };
        let most = open.iter().copied().max().unwrap();
        let other = (0..).zip(&open).filter(|(_, seconds)| **seconds != most);
        let center = WorkCenterCapacity {
            number: calendar.calendar_id.0.clone(),
            unlimited: false,
            weekly: [hours(most); 7],
            dates: other
                .map(|(day, seconds)| (date(day), hours(*seconds)))
                .collect(),
        };
        (ExtKey(calendar.calendar_id.0.clone()), center)
    });
    let routes = plant.schedule.operations.iter().map(|(revision, route)| {
        let steps = route.iter().map(|step| {
            let ResourceSelector::Specific(station) = &step.requirements[0].selector else {
                unreachable!("each step has its own station")
            };
            // A fixed time counts as setup, and then the units take almost no time.
            let (fixed_s, run_rate) = match step.run_duration {
                RunDuration::RatePerHour(rate) | RunDuration::ConvertedRate { rate, .. } => {
                    (0, rate)
                }
                RunDuration::FixedSeconds(seconds) => (seconds, units(1_000_000_000)),
            };
            CapacityOperation {
                bom_operation_id: ExtKey(format!("{} {}", revision.0, step.line_number)),
                work_center_id: ExtKey(station.0.clone()),
                setup_s: (step.base_setup_s + fixed_s).into(),
                run_rate,
            }
        });
        (ExtKey(revision.0.clone()), steps.collect())
    });
    plant.catalog.capacity = Some(CapacityInput {
        work_centers: work_centers.collect(),
        routes: routes.collect(),
        ..CapacityInput::default()
    });
}

/// Every random event with a noticeable effect.
pub fn all_events() -> Events {
    let late = |percent| LateVariant {
        percent: units(percent),
        days: Range::normal(units(1), units(5)),
    };
    Events {
        setup_time_pct: Some(Range::normal(units(-50), units(100))),
        run_time_pct: Some(Range::normal(units(-50), units(50))),
        variable_consumption_pct: Some(Range::normal(units(-10), units(20))),
        random_scrap_pct: Some(Range::normal(units(0), units(40))),
        late_purchases: Some(late(30)),
        late_transfers: Some(late(30)),
        station_stops: Some(StopVariant {
            mean_open_hours: units(12),
            repair_hours: Range::normal(Decimal::new(5, 1), units(20)),
        }),
        // The stored digests are older than the events of the vendors.
        vendor_performance: false,
        vendor_outages: None,
    }
}

/// One variant for each event: the events above and those of the vendors.
pub fn all_variants() -> EventVariants {
    let events = all_events();
    EventVariants {
        setup_time_pct: events.setup_time_pct.into_iter().collect(),
        run_time_pct: events.run_time_pct.into_iter().collect(),
        variable_consumption_pct: events.variable_consumption_pct.into_iter().collect(),
        random_scrap_pct: events.random_scrap_pct.into_iter().collect(),
        late_purchases: events.late_purchases.into_iter().collect(),
        late_transfers: events.late_transfers.into_iter().collect(),
        station_stops: events.station_stops.into_iter().collect(),
        // No vendor of these plants has own values.
        vendor_performance: vec![true],
        vendor_outages: vec![OutageVariant {
            mean_days_between: units(8),
            days: Range::normal(units(1), units(3)),
        }],
    }
}

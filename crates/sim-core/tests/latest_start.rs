//! The priority rule latest_start over many daily schedules of a simulated factory.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use std::collections::BTreeMap;

use common::{HOUR, Options, PlantBuilder, step, units};
use sched_core::schedule;
use sim_core::engine::RandomEvents;
use sim_core::fixture::{date, purchase, sale};
use sim_core::random::Trial;
use sim_core::settings::{Events, PriorityRule, Range, StopVariant};
use sim_core::world::Opening;

const HOUR_S: u64 = 3_600;

/// Item that a daily schedule starts first, for days 0 to 29, and the first one that really
/// starts. Also the number of schedules in which a repair closes the station.
fn first_starts(rule: PriorityRule, events: &Events) -> (Vec<String>, String, usize) {
    // One station with 16 hours each day. A needs 200 hours for day 40, and B needs 20
    // hours for day 30. Their common part arrives on day 29.
    let mut b = PlantBuilder::new(400);
    let [a, second, part] = ["A", "B", "P"].map(|name| b.item(name));
    let site = a.site_location_id.clone();
    b.station("M1", &site, &[(6 * HOUR, 22 * HOUR)], &[]);
    b.catalog.buy(&part, 40);
    for (node, days, hours) in [(&a, 40, 200), (&second, 30, 20)] {
        let work = step(10, "M1", 0, hours * HOUR_S);
        b.make(node, days, vec![work], &[(&part, units(1), 0)]);
    }
    let plant = b.build(Opening {
        purchases: vec![purchase("1", &part, 2, 29)],
        sales: vec![sale("1", &a, 1, 40), sale("2", &second, 1, 30)],
        ..Opening::default()
    });
    let events = RandomEvents::new(Trial { seed: 1, number: 1 }, events).unwrap();
    let options = Options {
        days: 60,
        release_days: 7,
        events: Some(&events),
        ..Options::default()
    };
    let mut prepared = plant.prepare(&options);
    prepared.policy.priority_policy = rule;
    // Both jobs must fit into each schedule.
    prepared.policy.display_horizon_days = 90;
    prepared.horizons = (0..60).map(|day| (date(day), date(day + 100))).collect();
    let run = plant.run_prepared(&prepared, &options);

    let mut first = Vec::new();
    let mut repairs = 0;
    for plan in &run.plans[..30] {
        let input = plan.sched_input();
        let calendars = input.calendars.iter();
        repairs += calendars
            .filter(|c| c.calendar_id.0.starts_with("busy "))
            .count();
        let orders = input.orders.iter();
        let items: BTreeMap<_, _> = orders.map(|o| (&o.order_ref, &o.item_id.0)).collect();
        assert_eq!(items.len(), 2, "both jobs wait");
        let result = schedule(input).unwrap();
        let next = result
            .operations
            .iter()
            .min_by_key(|op| op.scheduled_start_at.unwrap());
        first.push(items[&next.unwrap().op_key.order_ref].clone());
    }
    let started = run.log.started[0].node.item_id.0.clone();
    (first, started, repairs)
}

// Test 11 of the order, for the simulation.
#[test]
fn row_11_two_waiting_jobs_keep_their_order_over_30_daily_schedules() {
    let repairs = Events {
        station_stops: Some(StopVariant {
            mean_open_hours: units(40),
            repair_hours: Range::normal(units(20), units(60)),
        }),
        ..Events::default()
    };
    let days = |days: usize, item: &str| vec![item.to_owned(); days];
    for events in [Events::default(), repairs] {
        let closed = events.station_stops.is_some();
        for (rule, expected, started) in [
            // Latest start A = 40 - 200 / 16 = 27.5 and B = 30 - 20 / 16 = 28.75.
            (PriorityRule::LatestStart, days(30, "A"), "A"),
            // The ratio of B gets smaller than that of A on day 29.
            (
                PriorityRule::CriticalRatio,
                [days(29, "A"), days(1, "B")].concat(),
                "B",
            ),
            (PriorityRule::DueDate, days(30, "B"), "B"),
        ] {
            let (first, real, repairs) = first_starts(rule, &events);
            assert_eq!(first, expected, "{rule:?}, repairs: {closed}");
            assert_eq!(real, started, "{rule:?}, repairs: {closed}");
            assert_eq!(repairs > 3, closed, "{repairs}");
        }
    }
}

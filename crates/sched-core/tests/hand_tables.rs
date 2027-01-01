//! Finite schedules calculated by hand.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use sched_core::{
    BookingPhase::{Run, Setup},
    OperationScheduleStatus::{Scheduled, Unscheduled},
    fixture::{SnapshotBuilder, op_key, operation},
    material::{self, Consumer, MaterialContext, MaterialRow, Supply},
    shared::{
        Pool,
        SupplyLinks::{self, Fixed, Shared},
    },
    *,
};

const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;

fn at(day: i64, hour: i64) -> SchedTime {
    SchedTime(day * DAY + hour * HOUR)
}

fn id(name: &str) -> ExtKey {
    ExtKey(name.into())
}

fn shop() -> SnapshotBuilder {
    let mut b = SnapshotBuilder::default();
    b.config(Direction::Forward, MaterialConstraintMode::On, 12 * DAY);
    b.finite(PriorityPolicy::DueDate);
    b.local_days(13);
    let shifts = b
        .daily_shifts("open", 12, &[(8 * HOUR, 16 * HOUR)])
        .unwrap();
    b.resource("press", &shifts);
    b.resource("bench", &shifts);
    b
}

fn step(station: &str, hours: u64) -> SchedOperation {
    operation(
        station,
        if station == "bench" { 2 } else { 1 },
        ResourceSelector::Specific(id(station)),
        RunDuration::FixedSeconds(hours * 3600),
    )
}

fn key(job: &str, op: &str) -> OpKey {
    op_key(&OrderRef::WorkOrder(id(job)), op)
}

// Each interval gives the phase, day and two hours on that day.
type Row = (
    &'static str,
    &'static str,
    &'static str,
    Vec<(BookingPhase, i64, i64, i64)>,
);

fn work(job: &'static str, station: &'static str, day: i64, start: i64, end: i64) -> Row {
    (job, station, station, vec![(Run, day, start, end)])
}

#[track_caller]
fn check(s: SchedulingSnapshot, rows: &[Row], trips: &[(i64, i64, i64, i64)]) -> SchedulingResult {
    let r = common::checked(&s).unwrap();
    assert_eq!(r.operations.len(), rows.len());
    assert_eq!(
        r.bookings.len(),
        rows.iter().map(|row| row.3.len()).sum::<usize>()
    );
    for (job, op, station, intervals) in rows {
        let k = key(job, op);
        let actual = r.operations.iter().find(|o| o.op_key == k).unwrap();
        let start = intervals.first().map(|&(_, d, h, _)| at(d, h));
        let end = intervals.last().map(|&(_, d, _, h)| at(d, h));
        let status = if intervals.is_empty() {
            let missing = ExceptionType::MaterialUnavailable;
            assert_eq!(actual.status_reason, Some(missing));
            let messages: Vec<_> = r
                .exceptions
                .iter()
                .filter(|e| e.op_key.as_ref() == Some(&k))
                .map(|e| e.exception_type)
                .collect();
            assert_eq!(messages, [missing]);
            Unscheduled
        } else {
            Scheduled
        };
        assert_eq!(
            (
                actual.status,
                actual.scheduled_start_at,
                actual.scheduled_end_at
            ),
            (status, start, end),
            "{job} {op}"
        );
        let mut booked: Vec<_> = r
            .bookings
            .iter()
            .filter(|b| b.op_key == k)
            .map(|b| (b.phase, b.start_at, b.end_at, b.target.clone()))
            .collect();
        booked.sort_by_key(|b| b.1);
        let wanted: Vec<_> = intervals
            .iter()
            .map(|&(phase, d, a, b)| (phase, at(d, a), at(d, b), LoadTarget::Resource(id(station))))
            .collect();
        assert_eq!(booked, wanted, "{job} {op}");
    }
    let actual: Vec<_> = r
        .transfers
        .iter()
        .map(|t| (&t.transfer_ref, t.status, t.dispatch_at, t.arrival_at))
        .collect();
    let trip = TransferRef::PlannedOrder(id("trip"));
    let wanted: Vec<_> = trips
        .iter()
        .map(|&(d, h, e, k)| (&trip, Scheduled, Some(at(d, h)), Some(at(e, k))))
        .collect();
    assert_eq!(actual, wanted);
    r
}

#[test]
fn a_one_job() {
    let mut b = shop();
    b.order("A", DAY, [step("press", 3)]);
    let s = b.build();
    let r = check(s.clone(), &[work("A", "press", 0, 8, 11)], &[]);
    common::keys::check_shuffle_and_replacement(s.clone(), [1; 32]).unwrap();
    let mut moved = r.clone();
    moved.operations[0].scheduled_start_at = Some(at(0, 7));
    moved.operations[0].scheduled_end_at = Some(at(0, 10));
    moved.bookings[0].start_at = at(0, 7);
    moved.bookings[0].end_at = at(0, 10);
    assert!(verify_schedule(&s, &moved).is_err());
}

#[test]
fn b_overnight() {
    let mut b = shop();
    b.order("A", 2 * DAY, [step("press", 10)]);
    check(
        b.build(),
        &[(
            "A",
            "press",
            "press",
            vec![(Run, 0, 8, 16), (Run, 1, 8, 10)],
        )],
        &[],
    );
}

#[test]
fn c_earlier_due() {
    let mut b = shop();
    b.order("A", 3 * DAY, [step("press", 3)]);
    b.order("B", 2 * DAY, [step("press", 2)]);
    check(
        b.build(),
        &[work("B", "press", 0, 8, 10), work("A", "press", 0, 10, 13)],
        &[],
    );
}

#[test]
fn d_same_due() {
    let mut b = shop();
    b.order("A", 2 * DAY, [step("press", 3)]);
    b.order("B", 2 * DAY, [step("press", 2)]);
    check(
        b.build(),
        &[work("A", "press", 0, 8, 11), work("B", "press", 0, 11, 13)],
        &[],
    );
}

#[test]
fn e_setup() {
    let mut b = shop();
    let mut a = step("press", 2);
    a.base_setup_s = 3600;
    b.order("A", DAY, [a]);
    b.order("B", 2 * DAY, [step("press", 2)]);
    check(
        b.build(),
        &[
            (
                "A",
                "press",
                "press",
                vec![(Setup, 0, 8, 9), (Run, 0, 9, 11)],
            ),
            work("B", "press", 0, 11, 13),
        ],
        &[],
    );
}

fn gap(hours: u64) -> SchedulingSnapshot {
    let mut b = shop();
    b.order("X", DAY, [step("press", 2)]);
    b.order("Y", 2 * DAY, [step("press", hours)]);
    let mut s = b.build();
    s.orders[0].earliest_start_at = Some(at(0, 11));
    s
}

#[test]
fn f_fits() {
    check(
        gap(3),
        &[work("Y", "press", 0, 8, 11), work("X", "press", 0, 11, 13)],
        &[],
    );
}

#[test]
fn f_too_long() {
    check(
        gap(4),
        &[
            work("X", "press", 0, 11, 13),
            (
                "Y",
                "press",
                "press",
                vec![(Run, 0, 13, 16), (Run, 1, 8, 9)],
            ),
        ],
        &[],
    );
}

#[test]
fn g_two_steps() {
    let mut b = shop();
    b.order("A", DAY, [step("press", 2), step("bench", 3)]);
    check(
        b.build(),
        &[work("A", "press", 0, 8, 10), work("A", "bench", 0, 10, 13)],
        &[],
    );
}

#[test]
fn h_two_routes() {
    let mut b = shop();
    b.order("A", DAY, [step("press", 2), step("bench", 3)]);
    b.order("B", 2 * DAY, [step("press", 2), step("bench", 3)]);
    check(
        b.build(),
        &[
            work("A", "press", 0, 8, 10),
            work("A", "bench", 0, 10, 13),
            work("B", "press", 0, 10, 12),
            work("B", "bench", 0, 13, 16),
        ],
        &[],
    );
}

#[test]
fn i_two_presses() {
    let mut b = shop();
    let second = b.resource("press 2", &id("open"));
    let group = b.group("presses", &[id("press"), second]);
    for (name, day) in [("A", 1), ("B", 2), ("C", 3)] {
        b.order(
            name,
            day * DAY,
            [operation(
                "press",
                1,
                group.clone(),
                RunDuration::FixedSeconds(4 * 3600),
            )],
        );
    }
    check(
        b.build(),
        &[
            work("A", "press", 0, 8, 12),
            ("B", "press", "press 2", vec![(Run, 0, 8, 12)]),
            work("C", "press", 0, 12, 16),
        ],
        &[],
    );
}

#[test]
fn j_noon_purchase() {
    let mut b = shop();
    b.order("A", DAY, [step("press", 2)]);
    b.order("B", 2 * DAY, [step("press", 2)]);
    let mut s = b.build();
    let mut part = Pool::new("part");
    part.receipt("purchase", 1.into(), at(0, 12), None);
    part.need(key("A", "press").into(), 1.into());
    s.pools.push(part);
    check(
        s,
        &[work("B", "press", 0, 8, 10), work("A", "press", 0, 12, 14)],
        &[],
    );
}

fn parts(units: i32, days: &[i64]) -> SchedulingSnapshot {
    let mut b = shop();
    b.order("A", 3 * DAY, [step("press", 2)]);
    b.order("B", 2 * DAY, [step("press", 2)]);
    let mut s = b.build();
    let mut p = Pool::new("part");
    p.receipt("stock", 4.into(), at(0, 0), None);
    for &d in days {
        p.receipt(&format!("purchase {d}"), 4.into(), at(d, 0), None);
    }
    p.need(key("A", "press").into(), 4.into());
    p.need(key("B", "press").into(), units.into());
    s.pools.push(p);
    s
}

#[test]
fn k_stock_and_purchase() {
    check(
        parts(4, &[1]),
        &[work("B", "press", 0, 8, 10), work("A", "press", 1, 8, 10)],
        &[],
    );
}

#[test]
fn l_stock_only() {
    check(
        parts(4, &[]),
        &[
            work("B", "press", 0, 8, 10),
            ("A", "press", "press", vec![]),
        ],
        &[],
    );
}

#[test]
fn m_keep_two_for_b() {
    check(
        parts(6, &[1]),
        &[
            work("B", "press", 1, 8, 10),
            ("A", "press", "press", vec![]),
        ],
        &[],
    );
}

#[test]
fn n_second_purchase() {
    check(
        parts(6, &[1, 2]),
        &[work("B", "press", 1, 8, 10), work("A", "press", 2, 8, 10)],
        &[],
    );
}

fn route(
    dispatch: i64,
    transit: u32,
    origin_closed: &[i64],
    destination_closed: &[i64],
) -> SnapshotBuilder {
    let mut b = shop();
    for (site, closed) in [("site", origin_closed), ("east", destination_closed)] {
        let days: Vec<_> = (0..13)
            .filter(|d| !closed.contains(d))
            .map(|d| (d * DAY, (d + 1) * DAY, d * DAY))
            .collect();
        b.site_day_table(site, &days);
    }
    b.transfer(
        "trip",
        [&id("site"), &id("east")],
        dispatch * DAY,
        transit,
        10 * DAY,
    );
    b
}

#[test]
fn o_open_sites() {
    check(route(1, 2, &[], &[]).build(), &[], &[(1, 0, 3, 0)]);
}

#[test]
fn p_origin_closed() {
    check(route(5, 2, &[5, 6], &[]).build(), &[], &[(7, 0, 9, 0)]);
}

#[test]
fn q_destination_closed() {
    check(route(4, 1, &[], &[5, 6]).build(), &[], &[(4, 0, 7, 0)]);
}

// Each link supplies one unit. A purchase is ready at ten on the first day.
fn link(s: &mut SchedulingSnapshot, mode: SupplyLinks, links: &[(&str, Option<NodeKey>, NodeKey)]) {
    let mut rows = Vec::new();
    for (item, from, to) in links {
        if mode == Shared {
            let mut p = Pool::new(item);
            match from {
                Some(node) => p.output(node.clone(), 1.into(), None),
                None => p.receipt("purchase", 1.into(), at(0, 10), None),
            }
            p.need(to.clone(), 1.into());
            s.pools.push(p);
            continue;
        }
        let consumer = match to {
            NodeKey::Operation(k) => Consumer::Order(k.order_ref.clone(), None),
            NodeKey::Transfer(t) => Consumer::Transfer(t.clone()),
        };
        let supply = match from {
            Some(NodeKey::Operation(k)) => Supply::Order(k.order_ref.clone()),
            Some(NodeKey::Transfer(t)) => Supply::Transfer(t.clone()),
            None => Supply::External,
        };
        rows.push(MaterialRow {
            consumer,
            supply,
            ready_at: from.is_none().then_some(at(0, 10)),
            line: String::new(),
            item: None,
            growth: None,
            lot: None,
            lot_operation: None,
            has_unassigned: Some(false),
            uncertain: false,
        });
    }
    if mode == Fixed {
        let context = MaterialContext {
            scope: Default::default(),
            started: &Default::default(),
            ejected: &Default::default(),
        };
        let resolved = material::resolve(s, rows, &context);
        material::add_edges(s, resolved.edges, |_| EdgeLag::WallSeconds(0));
    }
}

#[test]
fn r_wheel_and_bike() {
    for mode in [Fixed, Shared] {
        let mut b = shop();
        b.order("wheel", DAY, [step("press", 4)]);
        b.order("bike", 2 * DAY, [step("bench", 2)]);
        let mut s = b.build();
        s.orders[0].item_id = id("wheel");
        s.orders[1].item_id = id("bike");
        link(
            &mut s,
            mode,
            &[(
                "wheel",
                Some(key("wheel", "press").into()),
                key("bike", "bench").into(),
            )],
        );
        check(
            s,
            &[
                work("wheel", "press", 0, 8, 12),
                work("bike", "bench", 0, 12, 14),
            ],
            &[],
        );
    }
}

#[test]
fn s_purchase_and_trip() {
    for mode in [Fixed, Shared] {
        let mut s = route(0, 2, &[], &[]).build();
        let trip = s.transfers[0].transfer_ref.clone().into();
        link(&mut s, mode, &[("item", None, trip)]);
        check(s, &[], &[(0, 10, 2, 10)]);
    }
}

fn pump(mode: SupplyLinks, purchase: bool) -> SchedulingSnapshot {
    let mut b = route(0, 1, &[], &[]);
    b.order("gear", DAY, [step("press", 3)]);
    b.order("pump", 3 * DAY, [step("bench", 2)]);
    let mut s = b.build();
    s.resources[1].site_location_id = id("east");
    s.orders[1].site_location_id = id("east");
    s.orders[0].item_id = id("gear");
    s.orders[1].item_id = id("pump");
    s.transfers[0].item_id = id("gear");
    s.transfers[0].due_at = at(2, 0);
    let gear = NodeKey::Operation(key("gear", "press"));
    let trip = NodeKey::Transfer(s.transfers[0].transfer_ref.clone());
    let mut links = vec![
        ("gear", Some(gear.clone()), trip.clone()),
        ("gear", Some(trip), key("pump", "bench").into()),
    ];
    if purchase {
        links.push(("part", None, gear));
    }
    link(&mut s, mode, &links);
    s
}

#[test]
fn t_gear_and_pump() {
    for mode in [Fixed, Shared] {
        check(
            pump(mode, false),
            &[
                work("gear", "press", 0, 8, 11),
                work("pump", "bench", 1, 11, 13),
            ],
            &[(0, 11, 1, 11)],
        );
    }
}

#[test]
fn u_purchase_for_gear() {
    for mode in [Fixed, Shared] {
        check(
            pump(mode, true),
            &[
                work("gear", "press", 0, 10, 13),
                work("pump", "bench", 1, 13, 15),
            ],
            &[(0, 13, 1, 13)],
        );
    }
}

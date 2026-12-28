//! Transfers between sites in all supported modes.

mod common;

use common::checked;
use common::keys::check_shuffle_and_replacement;
use sched_core::ExceptionType::{
    InsufficientLeadTime, LateFinish, MaterialDelayed, MaterialUnavailable, NoFitInHorizon,
    PastDueStart, PredecessorDelayed, PredecessorUnscheduled,
};
use sched_core::fixture::{SnapshotBuilder, op_key, operation};
use sched_core::{
    CapacityMode, Direction, EdgeLag, ExceptionType, ExtKey, LocalDay, MaterialConstraintMode,
    MaterialStatus, OperationScheduleStatus, OrderRef, PriorityPolicy, ResourceSelector,
    RunDuration, SchedError, SchedOperation, SchedTime, SchedulingResult, SchedulingSnapshot,
    TransferRef, schedule, verify_schedule,
};

const DAY: i64 = 86_400;
const DAYS: u32 = 14;

/// Seconds from the origin, which is D1 at 00:00.
fn at(day: i64, hour: i64) -> i64 {
    (day - 1) * DAY + hour * 3600
}

/// Three sites with a machine each and a receiving cutoff at midnight.
struct Shop {
    b: SnapshotBuilder,
    west: ExtKey,
    east: ExtKey,
}

impl Shop {
    fn new() -> Self {
        Self::closed(&[], &[])
    }

    /// Closes the given days at the west and the east site.
    fn closed(west: &[i64], east: &[i64]) -> Self {
        let mut b = SnapshotBuilder::default();
        let end = at(i64::from(DAYS), 0);
        b.config(Direction::Forward, MaterialConstraintMode::On, end);
        b.local_days(DAYS);
        for (name, closed) in [("west", west), ("east", east), ("north", &[][..])] {
            let days: Vec<_> = (1..=i64::from(DAYS))
                .filter(|day| !closed.contains(day))
                .map(|day| (at(day, 0), at(day, 24), at(day, 0)))
                .collect();
            b.site_day_table(name, &days);
            let open = b.calendar(name, &[(0, end)]);
            b.resource(name, &open);
        }
        Self {
            b,
            west: ExtKey("west".into()),
            east: ExtKey("east".into()),
        }
    }

    fn make(&mut self, name: &str, site: &str, hours: i64) -> OrderRef {
        self.b
            .order(name, at(12, 0), [work("work", 1, site, hours)])
    }

    /// Planned from D2, two days in transit, from west to east.
    fn ship(&mut self, name: &str) -> TransferRef {
        self.b
            .transfer(name, [&self.west, &self.east], at(2, 0), 2, at(12, 0))
    }

    fn supply(&mut self, from: &OrderRef, to: &TransferRef, days: u32) {
        self.b
            .edge(op_key(from, "work"), to.clone(), received("west", days));
    }

    fn receive(&mut self, from: &TransferRef, to: &OrderRef, days: u32) {
        self.b
            .edge(from.clone(), op_key(to, "work"), received("east", days));
    }
}

fn work(name: &str, line: i32, site: &str, hours: i64) -> SchedOperation {
    let run = RunDuration::FixedSeconds((hours * 3600).unsigned_abs());
    operation(
        name,
        line,
        ResourceSelector::Specific(ExtKey(site.into())),
        run,
    )
}

fn received(site: &str, days: u32) -> EdgeLag {
    EdgeLag::WorkingDays {
        site_day_table_id: ExtKey(site.into()),
        days,
    }
}

type Times = Option<(i64, i64)>;

fn trips(r: &SchedulingResult) -> Vec<Times> {
    r.transfers
        .iter()
        .map(|t| t.dispatch_at.zip(t.arrival_at).map(|(d, a)| (d.0, a.0)))
        .collect()
}

fn start(r: &SchedulingResult, order: &OrderRef, op: &str) -> Option<i64> {
    let key = op_key(order, op);
    let row = r.operations.iter().find(|o| o.op_key == key);
    row.and_then(|o| o.scheduled_start_at).map(|t| t.0)
}

fn reasons(r: &SchedulingResult) -> Vec<Option<ExceptionType>> {
    r.transfers.iter().map(|t| t.status_reason).collect()
}

/// Lists only messages that name a transfer.
fn messages(r: &SchedulingResult) -> Vec<(ExceptionType, Option<i64>)> {
    r.exceptions
        .iter()
        .filter(|e| e.transfer_ref.is_some())
        .inspect(|e| {
            assert!(e.order_ref.is_none() && e.op_key.is_none() && e.target.is_none());
        })
        .map(|e| (e.exception_type, e.occur_at.map(|t| t.0)))
        .collect()
}

/// Runs all modes. Without contention every trip and its messages are the same.
fn all_modes(mut s: SchedulingSnapshot) -> Result<SchedulingResult, SchedError> {
    let forward = check_shuffle_and_replacement(s.clone(), [7; 32])?;
    let same = |other: &SchedulingResult| {
        assert_eq!(other.transfers, forward.transfers);
        assert_eq!(messages(other), messages(&forward));
    };
    s.config.direction = Direction::Backward;
    same(&check_shuffle_and_replacement(s.clone(), [7; 32])?);
    s.config.direction = Direction::Forward;
    s.config.capacity_mode = CapacityMode::Finite;
    let finite = check_shuffle_and_replacement(s, [7; 32])?;
    same(&finite);
    assert_eq!(finite.operations, forward.operations);
    Ok(forward)
}

#[test]
fn test_01_dispatch_and_arrival_follow_the_production() -> Result<(), SchedError> {
    let mut shop = Shop::new();
    let part = shop.make("part", "west", 38);
    let ship = shop.ship("ship");
    let use_it = shop.make("use", "east", 1);
    shop.supply(&part, &ship, 0);
    shop.receive(&ship, &use_it, 0);
    let r = all_modes(shop.b.build())?;
    assert_eq!(trips(&r), [Some((at(2, 14), at(4, 14)))]);
    assert_eq!(start(&r, &use_it, "work"), Some(at(4, 14)));
    // The transfer misses its plan but is not late.
    assert_eq!(reasons(&r), [Some(PredecessorDelayed)]);
    assert_eq!(r.transfers[0].late_s, 0);
    assert_eq!(messages(&r), [(PredecessorDelayed, Some(at(4, 14)))]);
    Ok(())
}

#[test]
fn test_02_early_production_waits_for_the_planned_dispatch() -> Result<(), SchedError> {
    for release in [Some(SchedTime(at(4, 0))), None] {
        let mut shop = Shop::new();
        let part = shop.make("part", "west", 5);
        let ship = shop.ship("ship");
        let use_it = shop.make("use", "east", 1);
        shop.supply(&part, &ship, 0);
        shop.receive(&ship, &use_it, 0);
        let mut s = shop.b.build();
        // An order without an earliest start is the case without an early limit.
        s.orders[1].earliest_start_at = release;
        let r = all_modes(s)?;
        assert_eq!(trips(&r), [Some((at(2, 0), at(4, 0)))]);
        assert_eq!(start(&r, &use_it, "work"), Some(at(4, 0)));
        assert_eq!(reasons(&r), [None]);
        assert!(r.exceptions.is_empty());
    }
    Ok(())
}

#[test]
fn test_03_transfer_waits_for_its_last_supply() -> Result<(), SchedError> {
    let mut shop = Shop::new();
    let ship = shop.ship("ship");
    for (name, site, hours) in [("a", "west", 30), ("b", "north", 40)] {
        let part = shop.make(name, site, hours);
        shop.supply(&part, &ship, 0);
    }
    let r = all_modes(shop.b.build())?;
    assert_eq!(trips(&r), [Some((at(2, 16), at(4, 16)))]);
    Ok(())
}

#[test]
fn test_04_late_production_moves_both_transfers_in_a_row() -> Result<(), SchedError> {
    for (hours, first, second) in [
        (5, (at(2, 0), at(4, 0)), (at(4, 0), at(5, 0))),
        (38, (at(2, 14), at(4, 14)), (at(4, 14), at(5, 14))),
    ] {
        let mut shop = Shop::new();
        let part = shop.make("part", "west", hours);
        let ship = shop.ship("a");
        let north = ExtKey("north".into());
        let east = shop.east.clone();
        let next = shop
            .b
            .transfer("b", [&east, &north], at(4, 0), 1, at(12, 0));
        shop.supply(&part, &ship, 0);
        shop.b.edge(ship, next, received("east", 0));
        let r = all_modes(shop.b.build())?;
        assert_eq!(trips(&r), [Some(first), Some(second)]);
    }
    Ok(())
}

#[test]
fn test_05_closed_days_move_dispatch_and_arrival() -> Result<(), SchedError> {
    for (west, east, expected) in [
        (&[2, 3][..], &[][..], (at(4, 0), at(6, 0))),
        (&[][..], &[4, 5][..], (at(2, 14), at(6, 0))),
        (&[2][..], &[5][..], (at(3, 0), at(6, 0))),
    ] {
        let mut shop = Shop::closed(west, east);
        let part = shop.make("part", "west", 38);
        let ship = shop.ship("ship");
        shop.b
            .edge(op_key(&part, "work"), ship, EdgeLag::WallSeconds(0));
        let r = all_modes(shop.b.build())?;
        assert_eq!(trips(&r), [Some(expected)]);
        // Closed days alone are part of the plan and need no message.
        let missed = west.is_empty();
        assert_eq!(reasons(&r), [missed.then_some(PredecessorDelayed)]);
    }
    Ok(())
}

#[test]
fn test_06_zero_transit_days_need_both_sites_open() -> Result<(), SchedError> {
    for (west, east, expected) in [
        (&[2][..], &[3][..], at(4, 0)),
        (&[3][..], &[2, 4][..], at(5, 0)),
        (&[][..], &[][..], at(2, 14)),
    ] {
        let mut shop = Shop::closed(west, east);
        let part = shop.make("part", "west", 38);
        let ship = shop.ship("ship");
        shop.b
            .edge(op_key(&part, "work"), ship, EdgeLag::WallSeconds(0));
        let mut s = shop.b.build();
        s.transfers[0].transit_days = 0;
        assert_eq!(trips(&all_modes(s)?), [Some((expected, expected))]);
    }
    Ok(())
}

#[test]
fn test_07_goods_processing_counts_once_at_each_site() -> Result<(), SchedError> {
    let mut shop = Shop::new();
    let part = shop.make("part", "west", 38);
    let ship = shop.ship("ship");
    let use_it = shop.make("use", "east", 1);
    shop.supply(&part, &ship, 1);
    shop.receive(&ship, &use_it, 1);
    let r = all_modes(shop.b.build())?;
    assert_eq!(trips(&r), [Some((at(3, 0), at(5, 0)))]);
    assert_eq!(start(&r, &use_it, "work"), Some(at(6, 0)));
    Ok(())
}

#[test]
fn test_08_stock_and_purchases_set_the_dispatch() -> Result<(), SchedError> {
    let mut shop = Shop::new();
    shop.ship("a");
    shop.ship("b");
    shop.ship("c");
    let mut s = shop.b.build();
    s.transfers[1].material_status = MaterialStatus::ReadyAt(SchedTime(at(3, 0)));
    s.transfers[2].material_status = MaterialStatus::ReadyAt(SchedTime(at(1, 0)));
    let planned = Some((at(2, 0), at(4, 0)));
    let r = all_modes(s.clone())?;
    assert_eq!(trips(&r), [planned, Some((at(3, 0), at(5, 0))), planned]);
    assert_eq!(messages(&r), [(MaterialDelayed, Some(at(5, 0)))]);
    s.transfers[2].material_status = MaterialStatus::UnknownBlocked;
    s.config.material_mode = MaterialConstraintMode::Off;
    let r = all_modes(s)?;
    assert_eq!(trips(&r), [planned; 3]);
    assert!(r.exceptions.is_empty());
    Ok(())
}

#[test]
fn missing_planned_dispatch_leaves_at_the_origin() -> Result<(), SchedError> {
    let mut shop = Shop::closed(&[1], &[]);
    let ship = shop.ship("ship");
    let mut s = shop.b.build();
    s.transfers[0].planned_dispatch_at = None;
    assert_eq!(trips(&all_modes(s)?), [Some((at(2, 0), at(4, 0)))]);
    // Without a plan, a wait for the supply is not a delay.
    let mut shop = Shop::new();
    assert_eq!(shop.ship("ship"), ship);
    let part = shop.make("part", "west", 38);
    shop.supply(&part, &ship, 0);
    let mut s = shop.b.build();
    s.transfers[0].planned_dispatch_at = None;
    let r = all_modes(s)?;
    assert_eq!(trips(&r), [Some((at(2, 14), at(4, 14)))]);
    assert!(r.exceptions.is_empty());
    Ok(())
}

#[test]
fn test_09_unscheduled_supply_blocks_the_transfer_and_its_use() -> Result<(), SchedError> {
    for ejected in [false, true] {
        let mut shop = Shop::new();
        let part = shop.make("part", "west", 5);
        let ship = shop.ship("ship");
        let use_it = shop.make("use", "east", 1);
        shop.supply(&part, &ship, 0);
        shop.receive(&ship, &use_it, 0);
        let mut s = shop.b.build();
        let reason = if ejected {
            // The caller drops the order and its edge, and blocks the transfer.
            s.orders.remove(0);
            s.precedence_edges.remove(0);
            s.transfers[0].material_status = MaterialStatus::UnknownBlocked;
            MaterialUnavailable
        } else {
            s.orders[0].operations[0].material_status = MaterialStatus::UnknownBlocked;
            PredecessorUnscheduled
        };
        let r = all_modes(s)?;
        assert_eq!(trips(&r), [None]);
        assert_eq!(r.transfers[0].status, OperationScheduleStatus::Unscheduled);
        assert_eq!(messages(&r), [(reason, None)]);
        let row = r.operations.iter().find(|o| o.op_key.order_ref == use_it);
        assert_eq!(
            row.and_then(|o| o.status_reason),
            Some(PredecessorUnscheduled)
        );
    }
    Ok(())
}

#[test]
fn failed_supply_precedes_unknown_material_and_the_horizon() -> Result<(), SchedError> {
    let mut shop = Shop::new();
    let part = shop.make("part", "west", 5);
    let ship = shop.ship("ship");
    shop.supply(&part, &ship, 0);
    let mut s = shop.b.build();
    s.transfers[0].planned_dispatch_at = Some(SchedTime(at(11, 0)));
    assert_eq!(
        trips(&all_modes(s.clone())?),
        [Some((at(11, 0), at(13, 0)))]
    );
    // An arrival at the horizon still fits.
    s.transfers[0].transit_days = 3;
    assert_eq!(
        reasons(&all_modes(s.clone())?),
        [Some(InsufficientLeadTime)]
    );
    s.transfers[0].transit_days = 4;
    assert_eq!(messages(&all_modes(s.clone())?), [(NoFitInHorizon, None)]);
    s.transfers[0].transit_days = u32::MAX;
    assert_eq!(messages(&all_modes(s.clone())?), [(NoFitInHorizon, None)]);
    s.transfers[0].material_status = MaterialStatus::UnknownBlocked;
    assert_eq!(
        messages(&all_modes(s.clone())?),
        [(MaterialUnavailable, None)]
    );
    s.orders[0].operations[0].material_status = MaterialStatus::UnknownBlocked;
    assert_eq!(messages(&all_modes(s)?), [(PredecessorUnscheduled, None)]);
    Ok(())
}

#[test]
fn test_11_first_operation_waits_for_a_part_of_the_second() -> Result<(), SchedError> {
    let mut shop = Shop::new();
    let part = shop.make("part", "west", 38);
    let ship = shop.ship("ship");
    let two = [work("work", 1, "east", 1), work("last", 2, "east", 1)];
    let use_it = shop.b.order("use", at(12, 0), two);
    shop.supply(&part, &ship, 0);
    shop.b
        .edge(ship.clone(), op_key(&use_it, "last"), received("east", 0));
    let mut s = shop.b.build();
    let r = all_modes(s.clone())?;
    assert_eq!(start(&r, &use_it, "work"), Some(0));
    assert_eq!(start(&r, &use_it, "last"), Some(at(4, 14)));
    // Material scope "order" adds the same edge to the first operation.
    let mut edge = s.precedence_edges[1].clone();
    edge.successor = op_key(&use_it, "work").into();
    s.precedence_edges.push(edge);
    let r = all_modes(s)?;
    assert_eq!(start(&r, &use_it, "work"), Some(at(4, 14)));
    assert_eq!(start(&r, &use_it, "last"), Some(at(4, 15)));
    Ok(())
}

#[test]
fn late_arrivals_name_the_limit() -> Result<(), SchedError> {
    // Due exactly at the arrival is on time.
    for (hours, ready, due, expected) in [
        (5, 1, at(4, 0), None),
        (5, 1, at(3, 0), Some(InsufficientLeadTime)),
        (5, 5, at(4, 0), Some(MaterialDelayed)),
        (62, 1, at(4, 0), Some(InsufficientLeadTime)),
    ] {
        let mut shop = Shop::new();
        let part = shop.make("part", "west", hours);
        let ship = shop.ship("ship");
        shop.supply(&part, &ship, 0);
        let mut s = shop.b.build();
        s.transfers[0].due_at = SchedTime(due);
        s.transfers[0].material_status = MaterialStatus::ReadyAt(SchedTime(at(ready, 0)));
        let r = all_modes(s)?;
        let arrival = r.transfers[0].arrival_at.unwrap();
        assert_eq!(r.transfers[0].late_s, (arrival.0 - due).unsigned_abs());
        assert_eq!(reasons(&r), [expected]);
        let both =
            expected.map(|reason| [(reason, Some(arrival.0)), (LateFinish, Some(arrival.0))]);
        assert_eq!(messages(&r), both.as_slice().concat());
    }
    Ok(())
}

#[test]
fn late_material_of_the_supplier_is_a_delay_of_the_predecessor() -> Result<(), SchedError> {
    let mut shop = Shop::new();
    let part = shop.make("part", "west", 5);
    let ship = shop.ship("ship");
    shop.supply(&part, &ship, 0);
    let mut s = shop.b.build();
    s.transfers[0].due_at = SchedTime(at(4, 0));
    s.orders[0].operations[0].material_status = MaterialStatus::ReadyAt(SchedTime(at(3, 0)));
    let r = all_modes(s)?;
    assert_eq!(trips(&r), [Some((at(3, 5), at(5, 5)))]);
    assert_eq!(reasons(&r), [Some(PredecessorDelayed)]);
    // The supplier must finish on D2, before the transfer leaves.
    let supplier = &r.operations[0];
    assert_eq!(supplier.status_reason, Some(MaterialDelayed));
    assert_eq!(supplier.late_s, (at(3, 5) - at(2, 0)).unsigned_abs());
    Ok(())
}

#[test]
fn receiving_work_sets_the_deadline_of_the_supplier() -> Result<(), SchedError> {
    // The use needs its part on D6 at 23:00. East is closed on D5 and D6, so
    // the arrival must be on D4 and the dispatch before D3. West is closed on D2.
    let mut shop = Shop::closed(&[2], &[5, 6]);
    let part = shop.make("part", "west", 38);
    let ship = shop.ship("ship");
    let use_it = shop.make("use", "east", 1);
    shop.b
        .edge(op_key(&part, "work"), ship.clone(), EdgeLag::WallSeconds(0));
    shop.b
        .edge(ship, op_key(&use_it, "work"), EdgeLag::WallSeconds(0));
    let mut s = shop.b.build();
    s.orders[1].due_at = SchedTime(at(7, 0));
    let r = all_modes(s)?;
    assert_eq!(trips(&r), [Some((at(3, 0), at(7, 0)))]);
    // The latest dispatch is the last second of D1.
    let supplier = &r.operations[0];
    assert_eq!(supplier.late_s, (at(2, 14) - at(2, 0) + 1).unsigned_abs());
    // The transfer has its own due time and is on time.
    assert_eq!((r.transfers[0].late_s, reasons(&r)[0]), (0, None));
    Ok(())
}

#[test]
fn past_due_dispatch_counts_whole_days() -> Result<(), SchedError> {
    let mut shop = Shop::new();
    shop.ship("yesterday");
    shop.ship("today");
    let mut s = shop.b.build();
    // The run starts on D1 at 08:00.
    let shift = 8 * 3600;
    let move_back = |t: &mut SchedTime| t.0 -= shift;
    for day in &mut s.local_days {
        move_back(&mut day.start_at);
        move_back(&mut day.end_at);
    }
    for day in s
        .site_day_tables
        .iter_mut()
        .flat_map(|t| &mut t.working_days)
    {
        move_back(&mut day.day_start_at);
        move_back(&mut day.day_end_at);
        move_back(&mut day.cutoff_at);
    }
    s.config.horizon_end_at.0 -= DAY;
    s.calendars.iter_mut().for_each(|c| c.intervals.clear());
    s.transfers[0].planned_dispatch_at = Some(SchedTime(at(0, 0) - shift));
    s.transfers[1].planned_dispatch_at = Some(SchedTime(at(1, 0) - shift));
    let r = all_modes(s)?;
    assert_eq!(trips(&r), [Some((0, 2 * DAY)); 2]);
    assert_eq!(messages(&r), [(PastDueStart, Some(-DAY - shift))]);
    assert_eq!(reasons(&r), [None, None]);
    Ok(())
}

#[test]
fn backward_production_ends_in_time_for_the_forward_dispatch() -> Result<(), SchedError> {
    let mut shop = Shop::closed(&[2, 3], &[]);
    let part = shop.make("part", "west", 38);
    let ship = shop.ship("ship");
    let use_it = shop.make("use", "east", 1);
    shop.b.edge(
        op_key(&part, "work"),
        ship.clone(),
        EdgeLag::WallSeconds(3600),
    );
    shop.receive(&ship, &use_it, 0);
    let mut s = shop.b.build();
    s.config.direction = Direction::Backward;
    let r = checked(&s)?;
    // The transfer still leaves as soon as possible. Only the orders move.
    assert_eq!(trips(&r), [Some((at(4, 0), at(6, 0)))]);
    assert_eq!(start(&r, &part, "work"), Some(at(4, -39)));
    assert_eq!(start(&r, &use_it, "work"), Some(at(12, -1)));
    Ok(())
}

#[test]
fn finite_transfer_releases_urgent_work_before_the_next_pick() -> Result<(), SchedError> {
    let mut shop = Shop::new();
    let ship = shop.ship("ship");
    let urgent = shop.make("urgent", "east", 3);
    let later = shop.make("later", "east", 4);
    shop.receive(&ship, &urgent, 0);
    let mut s = shop.b.build();
    s.config.capacity_mode = CapacityMode::Finite;
    s.orders[0].due_at = SchedTime(at(5, 0));
    s.orders[1].earliest_start_at = Some(SchedTime(at(4, 0)));
    for policy in [PriorityPolicy::DueDate, PriorityPolicy::CriticalRatio] {
        s.config.priority_policy = policy;
        let r = checked(&s)?;
        assert_eq!(start(&r, &urgent, "work"), Some(at(4, 0)));
        assert_eq!(start(&r, &later, "work"), Some(at(4, 3)));
        assert!(r.bookings.iter().all(|b| b.op_key.op_id.0 == "work"));
    }
    Ok(())
}

#[test]
fn finite_wait_of_the_supplier_delays_the_transfer() -> Result<(), SchedError> {
    let mut shop = Shop::new();
    let rush = shop.make("rush", "west", 30);
    let part = shop.make("part", "west", 5);
    let ship = shop.ship("ship");
    shop.supply(&part, &ship, 0);
    let mut s = shop.b.build();
    s.config.capacity_mode = CapacityMode::Finite;
    s.orders[0].due_at = SchedTime(at(2, 6));
    s.transfers[0].due_at = SchedTime(at(4, 0));
    let r = check_shuffle_and_replacement(s, [3; 32])?;
    assert_eq!(start(&r, &rush, "work"), Some(0));
    assert_eq!(trips(&r), [Some((at(2, 11), at(4, 11)))]);
    let arrival = Some(at(4, 11));
    assert_eq!(
        messages(&r),
        [(PredecessorDelayed, arrival), (LateFinish, arrival)]
    );
    Ok(())
}

/// Replaces D4 by a day on which the clock moves by `step` hours at `change`.
fn change_clock(s: &mut SchedulingSnapshot, step: i64, change: i64) {
    let later = |t: &mut SchedTime| {
        if t.0 >= at(5, 0) {
            t.0 -= step * 3600;
        }
    };
    for day in &mut s.local_days {
        later(&mut day.start_at);
        later(&mut day.end_at);
    }
    for day in s
        .site_day_tables
        .iter_mut()
        .flat_map(|t| &mut t.working_days)
    {
        later(&mut day.day_start_at);
        later(&mut day.day_end_at);
        later(&mut day.cutoff_at);
    }
    s.local_days[3].clock_change_at = Some(SchedTime(change));
}

#[test]
fn transit_keeps_the_local_time_across_a_clock_change() -> Result<(), SchedError> {
    // Each row gives the step, the change, the dispatch and the elapsed arrival.
    for (step, change, dispatch, arrival) in [
        // The clock goes from 02:00 to 03:00 on D4.
        (1, at(4, 2), at(2, 1), at(4, 1)),
        (1, at(4, 2), at(2, 3), at(4, 2)),
        (1, at(4, 2), at(2, 14), at(4, 13)),
        (1, at(4, 2), at(3, 14), at(5, 13)),
        // 02:00 does not exist and becomes 03:00.
        (1, at(4, 2), at(2, 2), at(4, 2)),
        // A dispatch at 14:00 summer time on the day of the change.
        (1, at(4, 2), at(4, 13), at(6, 13)),
        // The clock goes from 03:00 back to 02:00 on D4.
        (-1, at(4, 3), at(2, 1), at(4, 1)),
        // 02:00 exists twice. The later one counts.
        (-1, at(4, 3), at(2, 2), at(4, 3)),
        (-1, at(4, 3), at(2, 14), at(4, 15)),
        // Both dispatches at 02:00 local time arrive at 02:00 local time.
        (-1, at(4, 3), at(4, 2), at(6, 3)),
        (-1, at(4, 3), at(4, 3), at(6, 3)),
        // The clock goes from 00:00 to 01:00, so midnight becomes 01:00.
        (1, at(4, 0), at(2, 0), at(4, 0)),
        (1, at(4, 0), at(2, 1), at(4, 0)),
        // The clock goes from 24:00 back to 23:00 at the end of D4.
        (-1, at(4, 24), at(2, 23), at(4, 24)),
        (-1, at(4, 24), at(3, 0), at(5, 1)),
    ] {
        let mut shop = Shop::new();
        shop.ship("ship");
        let mut s = shop.b.build();
        change_clock(&mut s, step, change);
        s.config.horizon_end_at.0 -= DAY;
        s.calendars.iter_mut().for_each(|c| c.intervals.clear());
        s.transfers[0].planned_dispatch_at = Some(SchedTime(dispatch));
        let r = all_modes(s)?;
        assert_eq!(
            trips(&r),
            [Some((dispatch, arrival))],
            "step {step}, change {change}, dispatch {dispatch}"
        );
    }
    Ok(())
}

#[test]
fn test_13_verifier_rejects_wrong_trips() -> Result<(), SchedError> {
    let mut shop = Shop::closed(&[3], &[5]);
    let part = shop.make("part", "west", 38);
    let ship = shop.ship("ship");
    let use_it = shop.make("use", "east", 1);
    shop.supply(&part, &ship, 0);
    shop.receive(&ship, &use_it, 0);
    let s = shop.b.build();
    let r = schedule(&s)?;
    assert_eq!(trips(&r), [Some((at(2, 14), at(4, 14)))]);
    verify_schedule(&s, &r)?;
    let moved = |dispatch: i64, arrival: i64| {
        let mut bad = r.clone();
        bad.transfers[0].dispatch_at = Some(SchedTime(dispatch));
        bad.transfers[0].arrival_at = Some(SchedTime(arrival));
        verify_schedule(&s, &bad)
    };
    // Before the supply is finished, and before the planned dispatch.
    assert!(moved(at(2, 13), at(4, 13)).is_err_and(|e| e.is_precedence_violation()));
    assert!(moved(at(1, 13), at(4, 0)).is_err_and(|e| e.is_precedence_violation()));
    // Transit that is one second too short or too long.
    assert!(moved(at(2, 14), at(4, 14) - 1).is_err_and(|e| e.is_precedence_violation()));
    assert!(moved(at(2, 14), at(4, 14) + 1).is_err_and(|e| e.is_precedence_violation()));
    // Closed days at the destination and at the origin.
    assert!(moved(at(2, 14), at(5, 0)).is_err_and(|e| e.is_calendar_violation()));
    assert!(moved(at(3, 0), at(6, 0)).is_err_and(|e| e.is_calendar_violation()));
    // An arrival before the dispatch.
    assert!(moved(at(4, 0), at(2, 0)).is_err_and(|e| e.is_invalid_result()));
    // A later arrival than the start of the receiving operation.
    assert!(moved(at(4, 0), at(6, 0)).is_err_and(|e| e.is_precedence_violation()));
    Ok(())
}

#[test]
fn verifier_checks_status_lateness_material_and_messages() -> Result<(), SchedError> {
    let mut shop = Shop::new();
    shop.ship("a");
    shop.ship("b");
    let mut s = shop.b.build();
    s.transfers[0].material_status = MaterialStatus::ReadyAt(SchedTime(at(3, 0)));
    s.transfers[0].due_at = SchedTime(at(4, 0));
    let r = checked(&s)?;
    assert_eq!(
        messages(&r),
        [
            (MaterialDelayed, Some(at(5, 0))),
            (LateFinish, Some(at(5, 0)))
        ]
    );
    let check = |change: &dyn Fn(&mut SchedulingResult)| {
        let mut bad = r.clone();
        change(&mut bad);
        verify_schedule(&s, &bad).unwrap_err()
    };
    assert!(check(&|r| r.transfers[0].late_s -= 1).is_invalid_result());
    assert!(check(&|r| r.transfers[0].status_reason = None).is_invalid_result());
    assert!(
        check(&|r| r.transfers[1].status_reason = Some(PredecessorDelayed)).is_invalid_result()
    );
    assert!(
        check(&|r| r.transfers[1].status = OperationScheduleStatus::Unscheduled)
            .is_invalid_result()
    );
    assert!(check(&|r| drop(r.transfers.pop())).is_invalid_result());
    assert!(check(&|r| r.transfers.push(r.transfers[0].clone())).is_duplicate_key());
    assert!(check(&|r| r.transfers[1].transfer_ref = TransferRef::TransferOrderLine(ExtKey("b".into()))).is_invalid_result());
    for index in 0..2 {
        assert!(check(&|r| drop(r.exceptions.remove(index))).is_missing_exception());
        assert!(check(&|r| r.exceptions.push(r.exceptions[index].clone())).is_missing_exception());
        assert!(check(&|r| r.exceptions[index].occur_at = None).is_missing_exception());
        assert!(
            check(&|r| {
                r.exceptions[index].transfer_ref = Some(r.transfers[1].transfer_ref.clone());
            })
            .is_missing_exception()
        );
    }
    let held = check(&|r| {
        let row = &mut r.transfers[1];
        row.status = OperationScheduleStatus::Unscheduled;
        row.dispatch_at = None;
        row.arrival_at = None;
        row.status_reason = Some(PredecessorUnscheduled);
    });
    assert!(held.is_precedence_violation());
    // The same rows with other external parts.
    let mut other = s.clone();
    other.transfers[0].material_status = MaterialStatus::ReadyAt(SchedTime(at(3, 0) + 1));
    assert!(verify_schedule(&other, &r).is_err_and(|e| e.is_material_violation()));
    other.transfers[0].material_status = MaterialStatus::UnknownBlocked;
    assert!(verify_schedule(&other, &r).is_err_and(|e| e.is_material_violation()));
    // Without material checks, nothing holds the transfer until D3.
    other.config.material_mode = MaterialConstraintMode::Off;
    assert!(verify_schedule(&other, &r).is_err_and(|e| e.is_idle_time_violation()));
    Ok(())
}

#[test]
fn invalid_transfer_inputs_are_rejected() -> Result<(), SchedError> {
    let mut shop = Shop::new();
    let part = shop.make("part", "west", 5);
    let ship = shop.ship("ship");
    shop.supply(&part, &ship, 0);
    let s = shop.b.build();
    schedule(&s)?;
    let fails = |change: &dyn Fn(&mut SchedulingSnapshot)| {
        let mut bad = s.clone();
        change(&mut bad);
        schedule(&bad).unwrap_err()
    };
    let missing = || ExtKey("missing".into());
    assert!(fails(&|s| s.transfers[0].quantity = 0.into()).is_invalid_snapshot());
    assert!(
        fails(&|s| s.transfers[0].dst_site_location_id = ExtKey("west".into()))
            .is_invalid_snapshot()
    );
    assert!(fails(&|s| s.transfers[0].dst_site_location_id = missing()).is_missing_reference());
    assert!(fails(&|s| s.transfers.push(s.transfers[0].clone())).is_duplicate_key());
    assert!(
        fails(&|s| {
            let mut other = s.transfers[0].clone();
            other.transfer_ref = TransferRef::FirmPlannedOrder(missing());
            s.transfers.push(other);
        })
        .is_duplicate_key()
    );
    assert!(fails(&|s| s.transfers.clear()).is_missing_reference());
    assert!(fails(&|s| s.local_days.clear()).is_invalid_snapshot());
    assert!(
        fails(&|s| s.local_days.retain(|day| day.start_at.0 != at(4, 0))).is_invalid_snapshot()
    );
    assert!(fails(&|s| s.local_days.truncate(13)).is_invalid_snapshot());
    assert!(
        fails(&|s| s.local_days[2].clock_change_at = Some(SchedTime(at(3, 2))))
            .is_invalid_snapshot()
    );
    assert!(
        fails(&|s: &mut SchedulingSnapshot| {
            s.local_days[2] = LocalDay {
                end_at: SchedTime(at(3, 23)),
                ..s.local_days[2]
            };
            s.local_days[3].start_at = SchedTime(at(3, 23));
        })
        .is_invalid_snapshot()
    );
    assert!(
        fails(&|s| s.site_day_tables[1].working_days[4].day_end_at.0 -= 1).is_invalid_snapshot()
    );
    let cycle = fails(&|s| {
        let mut back = s.precedence_edges[0].clone();
        std::mem::swap(&mut back.predecessor, &mut back.successor);
        s.precedence_edges.push(back);
    });
    assert!(cycle.is_precedence_cycle());
    assert!(cycle.to_string().contains("transfer ship"), "{cycle}");
    // Without transfers the day list plays no part.
    let mut empty = SnapshotBuilder::default().build();
    empty.local_days = vec![s.local_days[3]];
    schedule(&empty).map(|_| ())
}

/// Replaces the row of the only transfer and the messages that name it.
fn replaced(r: &SchedulingResult, trip: Times, reason: Option<ExceptionType>) -> SchedulingResult {
    let mut bad = r.clone();
    let mut message = bad.exceptions.first().cloned();
    let row = &mut bad.transfers[0];
    row.dispatch_at = trip.map(|(at, _)| SchedTime(at));
    row.arrival_at = trip.map(|(_, at)| SchedTime(at));
    row.status = match trip {
        Some(_) => OperationScheduleStatus::Scheduled,
        None => OperationScheduleStatus::Unscheduled,
    };
    row.status_reason = reason;
    if let Some(message) = &mut message
        && let Some(reason) = reason
    {
        message.exception_type = reason;
        message.occur_at = row.arrival_at;
    }
    bad.exceptions = message.filter(|_| reason.is_some()).into_iter().collect();
    bad
}

#[test]
fn verifier_accepts_only_the_first_possible_trip() -> Result<(), SchedError> {
    // Production ends on D3 at 14:00, or the parts arrive then.
    for (transit, by_parts) in [(2, false), (0, false), (2, true), (0, true)] {
        let mut shop = Shop::new();
        let ship = shop.ship("ship");
        if !by_parts {
            let part = shop.make("part", "west", 62);
            shop.supply(&part, &ship, 0);
        }
        let mut s = shop.b.build();
        s.transfers[0].transit_days = transit;
        if by_parts {
            s.transfers[0].material_status = MaterialStatus::ReadyAt(SchedTime(at(3, 14)));
        }
        let days = i64::from(transit);
        for (mode, direction) in [
            (CapacityMode::Infinite, Direction::Forward),
            (CapacityMode::Infinite, Direction::Backward),
            (CapacityMode::Finite, Direction::Forward),
        ] {
            s.config.capacity_mode = mode;
            s.config.direction = direction;
            // Leave production where it is, so that a later dispatch keeps its bound.
            s.orders
                .iter_mut()
                .for_each(|o| o.due_at = SchedTime(at(3, 14)));
            let r = checked(&s)?;
            assert_eq!(trips(&r), [Some((at(3, 14), at(3 + days, 14)))]);
            let reason = r.transfers[0].status_reason;
            verify_schedule(&s, &replaced(&r, trips(&r)[0], reason))?;
            for later in [1, 24 * 3600] {
                let trip = Some((at(3, 14) + later, at(3 + days, 14) + later));
                let check = verify_schedule(&s, &replaced(&r, trip, reason));
                assert!(check.is_err_and(|e| e.is_idle_time_violation()));
            }
            let check = verify_schedule(&s, &replaced(&r, None, Some(NoFitInHorizon)));
            assert!(check.is_err_and(|e| e.is_invalid_result()));
        }
    }
    Ok(())
}

#[test]
fn moved_supply_keeps_a_transfer_outside_the_horizon() -> Result<(), SchedError> {
    // A dispatch at 02:30 arrives at 03:30 on D4, because 02:30 does not exist.
    // A dispatch at 03:00 would arrive at 03:00, which is before the horizon.
    let mut shop = Shop::new();
    let part = shop.make("part", "west", 26);
    let ship = shop.ship("ship");
    shop.b
        .edge(op_key(&part, "work"), ship, EdgeLag::WallSeconds(0));
    let mut s = shop.b.build();
    change_clock(&mut s, 1, at(4, 2));
    s.config.horizon_end_at = SchedTime(at(4, 2) + 900);
    for calendar in &mut s.calendars {
        calendar.intervals[0].end_at = s.config.horizon_end_at;
    }
    s.orders[0].operations[0].run_duration = RunDuration::FixedSeconds(26 * 3600 + 1800);
    s.orders[0].due_at = SchedTime(at(2, 3));
    let r = all_modes(s.clone())?;
    assert_eq!(messages(&r), [(NoFitInHorizon, None)]);
    s.config.direction = Direction::Backward;
    let r = checked(&s)?;
    assert_eq!(start(&r, &part, "work"), Some(1800));
    Ok(())
}

#[test]
fn material_delays_only_a_dispatch_that_could_be_earlier() -> Result<(), SchedError> {
    // West is closed on D3. The supplier waits for its own parts and ends on
    // D3 at 10:00, so the dispatch is on D4 even without other parts.
    for (ready, dispatch, expected) in [
        (at(3, 20), at(4, 0), PredecessorDelayed),
        (at(4, 6), at(4, 6), MaterialDelayed),
    ] {
        for late in [false, true] {
            let mut shop = Shop::closed(&[3], &[]);
            let part = shop.make("part", "west", 10);
            let ship = shop.ship("ship");
            shop.b
                .edge(op_key(&part, "work"), ship, EdgeLag::WallSeconds(0));
            let mut s = shop.b.build();
            s.orders[0].operations[0].material_status =
                MaterialStatus::ReadyAt(SchedTime(at(3, 0)));
            s.transfers[0].material_status = MaterialStatus::ReadyAt(SchedTime(ready));
            if late {
                s.transfers[0].due_at = SchedTime(at(4, 0));
            }
            let r = all_modes(s)?;
            assert_eq!(trips(&r), [Some((dispatch, dispatch + 2 * DAY))]);
            assert_eq!(r.transfers[0].late_s > 0, late);
            assert_eq!(reasons(&r), [Some(expected)], "late {late}");
        }
    }
    Ok(())
}

#[test]
fn verifier_rejects_times_past_the_number_range() -> Result<(), SchedError> {
    let mut shop = Shop::new();
    shop.ship("ship");
    let mut s = shop.b.build();
    let r = schedule(&s)?;
    // A first day before the origin gives a positive offset to local time.
    s.local_days.insert(
        0,
        LocalDay {
            start_at: SchedTime(-DAY),
            end_at: SchedTime(0),
            clock_change_at: None,
        },
    );
    s.config.horizon_end_at = SchedTime(i64::MAX);
    for table in &mut s.site_day_tables {
        table.working_days[13].day_end_at = SchedTime(i64::MAX);
    }
    let far = i64::MAX - 10;
    let check = verify_schedule(&s, &replaced(&r, Some((far, far)), None));
    assert!(check.is_err_and(|e| e.is_precedence_violation()));
    s.transfers[0].planned_dispatch_at = Some(SchedTime(far));
    assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_precedence_violation()));
    Ok(())
}

fn shared_trip(day: i64) -> SchedulingSnapshot {
    let mut shop = Shop::new();
    shop.b.finite(PriorityPolicy::DueDate);
    let id = shop.ship("trip");
    let mut s = shop.b.build();
    let mut p = sched_core::shared::Pool::new("part");
    p.need(id.into(), 1.into(), SchedTime(0));
    p.receipt("buy", 1.into(), SchedTime(at(day, 0)), None);
    s.pools.push(p);
    s
}
#[test]
fn shared_no_fit() -> Result<(), SchedError> {
    let s = shared_trip(13);
    let r = schedule(&s)?;
    assert_eq!(r.transfers[0].status_reason, Some(NoFitInHorizon));
    verify_schedule(&s, &r)
}
#[test]
fn shared_idle() -> Result<(), SchedError> {
    let mut s = shared_trip(10);
    let r = schedule(&s)?;
    s.pools[0].receipt("stock", 1.into(), SchedTime(0), None);
    assert!(verify_schedule(&s, &r).is_err());
    Ok(())
}
#[test]
fn shared_false_shortage() -> Result<(), SchedError> {
    let mut s = shared_trip(10);
    s.pools[0].receipts.clear();
    let r = schedule(&s)?;
    s.pools[0].receipt("stock", 1.into(), SchedTime(0), None);
    assert!(verify_schedule(&s, &r).is_err());
    Ok(())
}

#[test]
fn shared_random_plants() -> Result<(), SchedError> {
    use proptest::{
        prelude::RngExt,
        test_runner::{RngAlgorithm, TestRng},
    };
    use rust_decimal::Decimal;
    use sched_core::{
        material::{Consumer, MaterialContext, MaterialRow, Supply, add_edges, resolve},
        shared::Pool,
    };
    for seed in 0u64..500 {
        let mut rng = TestRng::from_seed(RngAlgorithm::ChaCha, &seed.to_le_bytes().repeat(4));
        let mut shop = Shop::new();
        shop.b.finite(PriorityPolicy::LatestStart);
        let group = shop
            .b
            .group("both", &[shop.west.clone(), shop.east.clone()]);
        let mut jobs = Vec::new();
        for name in ["make", "other", "first", "second", "finish", "last"] {
            let id = shop.b.order(
                name,
                at(rng.random_range(4..12), 0),
                [operation(
                    "work",
                    1,
                    group.clone(),
                    RunDuration::FixedSeconds(rng.random_range(1..7200)),
                )],
            );
            jobs.push(op_key(&id, "work"));
        }
        let trip = shop.ship("move");
        let urgent = shop.ship("urgent");
        let later = shop.ship("wait");
        shop.b.edge(
            jobs[0].clone(),
            urgent.clone(),
            EdgeLag::WallSeconds(3 * 86400),
        );
        let mut s = shop.b.build();
        s.resources.retain(|r| r.id != ExtKey("north".into()));
        let mut raw = Pool::new("raw");
        let mut part = Pool::new("part");
        let mut moved = Pool::new("moved");
        let mut kit = Pool::new("kit");
        for i in 0..2 {
            let qty = Decimal::from(rng.random_range(1..5));
            raw.receipt(
                "lot",
                qty,
                SchedTime(at(rng.random_range(1..4), 0)),
                Some(SchedTime(at(rng.random_range(6..12), 0))),
            );
            raw.need(jobs[i].clone().into(), qty, SchedTime(0));
            part.output(jobs[i].clone().into(), 1.into(), None);
            moved.need(jobs[i + 2].clone().into(), 1.into(), SchedTime(0));
            kit.output(jobs[i + 2].clone().into(), 1.into(), None);
            kit.need(jobs[i + 4].clone().into(), 1.into(), SchedTime(0));
        }
        part.need(trip.clone().into(), 1.into(), SchedTime(0));
        part.need(jobs[4].clone().into(), 1.into(), SchedTime(0));
        moved.output(trip.into(), 1.into(), None);
        moved.receipt(
            "buy",
            1.into(),
            SchedTime(at(rng.random_range(1..6), 0)),
            None,
        );
        let row = MaterialRow {
            consumer: Consumer::Order(jobs[5].order_ref.clone(), None),
            line: "reserved".into(),
            item: None,
            growth: None,
            lot: None,
            lot_operation: None,
            has_unassigned: Some(false),
            supply: Supply::Order(jobs[0].order_ref.clone()),
            uncertain: false,
            ready_at: None,
        };
        let links = resolve(
            &mut s,
            [row],
            &MaterialContext {
                scope: Default::default(),
                started: &Default::default(),
                ejected: &Default::default(),
            },
        );
        add_edges(&mut s, links.edges, |_| EdgeLag::WallSeconds(0));
        // A sale beyond the horizon leaves reserved inventory but no visible demand.
        let mut input = mrp_core::fixture::SnapshotBuilder::default();
        let item = input.item("reserved");
        let units = rng.random_range(1..5);
        input.free_stock(&item, units);
        input.hard_inventory(&item, rng.random_range(1..6));
        let mut claims = Pool::new("reserved");
        for pool in mrp_core::shared::pools(&input.build()).unwrap() {
            for receipt in pool.supplies {
                claims.receipt("stock", receipt.quantity, SchedTime(0), None);
            }
        }
        claims.receipt("later", units.into(), SchedTime(at(9, 0)), None);
        for id in [urgent, later] {
            claims.need(id.into(), units.into(), SchedTime(0));
        }
        let mut extra = Pool::new("extra");
        extra.output(jobs[1].clone().into(), 1.into(), None);
        extra.need(jobs[4].clone().into(), 1.into(), SchedTime(0));
        s.pools = vec![raw, part, moved, kit, claims, extra];
        let covered = s.pools.iter().all(|p| {
            let stock: Decimal = p
                .receipts
                .iter()
                .filter(|r| r.at <= s.config.horizon_end_at)
                .map(|r| r.qty)
                .sum();
            let made: Decimal = p.outputs.iter().map(|r| r.1).sum();
            stock + made >= p.needs.iter().map(|r| r.1).sum::<Decimal>()
        });
        let r = schedule(&s)?;
        verify_schedule(&s, &r)?;
        assert!(
            covered
                && r.operations.iter().all(|o| o.scheduled_start_at.is_some())
                && r.transfers.iter().all(|t| t.dispatch_at.is_some()),
            "seed {seed}"
        );
        assert_eq!(
            r.transfers
                .iter()
                .find(|t| t.transfer_ref == TransferRef::PlannedOrder(ExtKey("wait".into())))
                .unwrap()
                .dispatch_at,
            Some(SchedTime(at(9, 0))),
            "seed {seed}"
        );
        s.orders.reverse();
        s.transfers.reverse();
        s.resources.reverse();
        s.pools.reverse();
        for p in &mut s.pools {
            p.needs.reverse();
            p.receipts.reverse();
            p.outputs.reverse();
        }
        assert_eq!(r, schedule(&s)?, "seed {seed}");
    }
    Ok(())
}

#[test]
fn a_later_pick_can_move_a_trip_back_inside_the_horizon() -> Result<(), SchedError> {
    let mut shop = Shop::new();
    shop.b.finite(PriorityPolicy::DueDate);
    let trip = shop.ship("trip");
    let job = shop.make("maker", "west", 1);
    let mut s = shop.b.build();
    let mut pool = sched_core::shared::Pool::new("part");
    pool.need(trip.into(), 1.into(), SchedTime(0));
    pool.receipt("buy", 1.into(), SchedTime(at(13, 0)), None);
    pool.output(op_key(&job, "work").into(), 1.into(), None);
    s.pools.push(pool);
    let r = schedule(&s)?;
    assert_eq!(r.transfers[0].dispatch_at, Some(SchedTime(at(2, 0))));
    verify_schedule(&s, &r)
}

#[test]
fn processing_can_end_past_the_horizon() -> Result<(), SchedError> {
    let mut shop = Shop::new();
    shop.b.finite(PriorityPolicy::DueDate);
    let trip = shop.ship("trip");
    let job = shop.make("maker", "west", 1);
    let mut s = shop.b.build();
    s.config.horizon_end_at.0 -= DAY;
    for calendar in &mut s.calendars {
        calendar.intervals[0].end_at = s.config.horizon_end_at;
    }
    let mut pool = sched_core::shared::Pool::new("part");
    pool.need(trip.into(), 1.into(), SchedTime(0));
    pool.output(
        op_key(&job, "work").into(),
        1.into(),
        Some(received("west", 13)),
    );
    s.pools.push(pool);
    let r = schedule(&s)?;
    assert_eq!(r.transfers[0].status_reason, Some(NoFitInHorizon));
    verify_schedule(&s, &r)
}

#[test]
fn transfer_waits_for_claim() -> Result<(), SchedError> {
    let mut shop = Shop::new();
    shop.b.finite(PriorityPolicy::DueDate);
    let a = shop.ship("a");
    let b = shop.ship("b");
    let job = shop.make("0", "west", 120);
    shop.supply(&job, &a, 0);
    let mut s = shop.b.build();
    let mut p = sched_core::shared::Pool::new("x");
    for trip in [a, b] {
        p.need(trip.into(), 4.into(), SchedTime(0));
    }
    for day in [1, 10] {
        p.receipt("buy", 4.into(), SchedTime(at(day, 0)), None);
    }
    s.pools.push(p);
    let r = schedule(&s)?;
    assert_eq!(r.transfers[1].dispatch_at, Some(SchedTime(at(10, 0))));
    verify_schedule(&s, &r)
}

#[test]
#[ignore = "release timing"]
fn many_dispatches() -> Result<(), SchedError> {
    let mut shop = Shop::new();
    shop.b.finite(PriorityPolicy::DueDate);
    let mut p = sched_core::shared::Pool::new("x");
    for i in 0..5000 {
        let trip = shop.ship(&format!("trip{i:04}"));
        let time = SchedTime(at(2, 0) + i);
        p.need(trip.into(), 1.into(), time);
        p.receipt("buy", 1.into(), time, None);
    }
    let mut s = shop.b.build();
    s.pools.push(p);
    let now = std::time::Instant::now();
    let r = schedule(&s)?;
    println!("schedule {:?}", now.elapsed());
    let now = std::time::Instant::now();
    verify_schedule(&s, &r)?;
    println!("verify {:?}", now.elapsed());
    assert!(r.transfers.iter().all(|t| t.dispatch_at.is_some()));
    Ok(())
}

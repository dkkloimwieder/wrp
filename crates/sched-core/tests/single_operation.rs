//! The public calculations for one operation agree with a whole schedule.

use proptest::prelude::*;
use sched_core::{
    BookingPhase, Direction, EdgeLag, MaterialConstraintMode, PriorityPolicy, ResourceSelector,
    RunDuration, SchedTime,
    fixture::{SnapshotBuilder, op_key, operation},
    project, ready_after, schedule,
};

const DAY: i64 = 86_400;
const HOUR: i64 = 3600;

proptest! {
    #[test]
    fn a_free_resource_gives_the_projected_window_and_the_ready_time(
        shifts in 1_i64..=20,
        work in (0_u64..=30, 0_u64..=60),
        interruptible in (any::<bool>(), any::<bool>()),
        from in 0_i64..=6 * 24,
        (closed, processing) in (0_usize..7, 0_u32..=3),
        finite in any::<bool>(),
    ) {
        let (setup, run) = (work.0 * 1800, work.1 * 1800);
        let horizon = 10 * DAY;
        let mut b = SnapshotBuilder::default();
        b.config(Direction::Forward, MaterialConstraintMode::Off, horizon);
        if finite {
            b.finite(PriorityPolicy::DueDate);
        }
        let calendar = b.daily_shifts("shift", 10, &[(2 * HOUR, (2 + shifts) * HOUR)])?;
        let always = b.calendar("always", &[(0, horizon)]);
        let machine = ResourceSelector::Specific(b.resource("machine", &calendar));
        let bench = ResourceSelector::Specific(b.resource("bench", &always));
        let days: Vec<_> = (0..12)
            .filter(|day| day % 7 != closed)
            .map(|day| i64::try_from(day).map(|day| (day * DAY, (day + 1) * DAY, day * DAY + 16 * HOUR)))
            .collect::<Result<_, _>>()?;
        let site = b.site_day_table("receiving", &days);
        let lag = EdgeLag::WorkingDays { site_day_table_id: site, days: processing };

        let mut step = operation("cut", 1, machine, RunDuration::FixedSeconds(run));
        step.base_setup_s = setup;
        (step.setup_interruptible, step.run_interruptible) = interruptible;
        let made = b.order("made", horizon, [step.clone()]);
        let used = b.order(
            "used",
            horizon,
            [operation("pack", 1, bench, RunDuration::FixedSeconds(0))],
        );
        b.edge(op_key(&made, "cut"), op_key(&used, "pack"), lag.clone());
        let mut snapshot = b.build();
        let from = SchedTime(from * HOUR);
        snapshot.orders[0].earliest_start_at = Some(from);
        let result = schedule(&snapshot)?;

        let window = project(&snapshot.calendars[0].intervals, &step, run, from);
        let cut = &result.operations[0];
        prop_assert_eq!(&cut.op_key, &op_key(&made, "cut"));
        prop_assert_eq!(cut.scheduled_start_at, window.as_ref().map(|w| w.start_at));
        prop_assert_eq!(cut.scheduled_end_at, window.as_ref().map(|w| w.end_at));
        let segments = |phase: BookingPhase| -> Vec<_> {
            let bookings = result.bookings.iter().filter(|b| b.phase == phase);
            bookings.map(|b| (b.start_at, b.end_at)).collect()
        };
        let projected = |spans: &[sched_core::TimeInterval]| -> Vec<_> {
            spans.iter().map(|span| (span.start_at, span.end_at)).collect()
        };
        let (setups, runs) = window
            .as_ref()
            .map_or_else(Default::default, |w| (projected(&w.setup), projected(&w.run)));
        prop_assert_eq!(segments(BookingPhase::Setup), setups);
        prop_assert_eq!(segments(BookingPhase::Run), runs);

        let table = &snapshot.site_day_tables[0].working_days;
        let usable = window
            .and_then(|w| ready_after(w.end_at, &lag, table, SchedTime(horizon)))
            .filter(|at| at.0 <= horizon);
        prop_assert_eq!(result.operations[1].scheduled_start_at, usable);
    }
}

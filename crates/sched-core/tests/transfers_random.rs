//! Random plants with transfers, checked against a plain hourly calculation.
#![expect(
    clippy::unwrap_used,
    reason = "The generator bounds every index and names every row."
)]

mod common;

use std::collections::BTreeMap;

use common::keys::check_shuffle_and_replacement;
use proptest::prelude::RngExt;
use proptest::test_runner::{RngAlgorithm, TestRng};
use sched_core::fixture::{SnapshotBuilder, op_key, operation};
use sched_core::{
    CapacityMode, Direction, EdgeLag, ExceptionType, ExtKey, LocalDay, MaterialConstraintMode,
    MaterialStatus, NodeKey, PriorityPolicy, ResourceSelector, RunDuration, SchedError, SchedTime,
    SchedulingResult, SchedulingSnapshot, SiteWorkingDay,
};

const HOUR: i64 = 3600;
const DAYS: i64 = 12;
const CASES: u32 = 400;

/// Date and clock hour of every hour from the first local midnight.
struct Hours {
    first: i64,
    dates: Vec<(i64, i64)>,
    // Date on which the clock moves, and by how many hours.
    change: Option<(i64, i64)>,
}

impl Hours {
    /// The clock moves from 02:00 to 03:00, or from 03:00 to 02:00.
    fn new(first: i64, change: Option<(i64, i64)>) -> Self {
        let mut dates = Vec::new();
        for date in 0..DAYS {
            let clock: Vec<_> = match change {
                Some((day, 1)) if day == date => (0..24).filter(|h| *h != 2).collect(),
                Some((day, _)) if day == date => (0..3).chain(2..24).collect(),
                _ => (0..24).collect(),
            };
            dates.extend(clock.into_iter().map(|hour| (date, hour)));
        }
        Self {
            first,
            dates,
            change,
        }
    }

    fn time(&self, index: usize) -> i64 {
        self.first + i64::try_from(index).unwrap() * HOUR
    }

    /// Finds the later of two equal clock times, and the next time for a gap.
    fn find(&self, date: i64, hour: i64) -> Option<i64> {
        let exact = self.dates.iter().rposition(|d| *d == (date, hour));
        let found = exact.or_else(|| self.dates.iter().rposition(|d| *d == (date, hour + 1)));
        found.map(|i| self.time(i))
    }

    fn local_days(&self) -> Vec<LocalDay> {
        (0..DAYS)
            .map(|date| {
                let start = self.find(date, 0).unwrap();
                let end = self.find(date + 1, 0);
                let step = self.change.filter(|c| c.0 == date).map(|c| c.1);
                LocalDay {
                    start_at: SchedTime(start),
                    end_at: SchedTime(end.unwrap_or(self.time(self.dates.len()))),
                    clock_change_at: step
                        .map(|step| SchedTime(start + if step == 1 { 2 } else { 3 } * HOUR)),
                }
            })
            .collect()
    }

    fn shifted(&self, at: i64, days: i64) -> Option<i64> {
        let index = usize::try_from((at - self.first) / HOUR).ok()?;
        let (date, hour) = *self.dates.get(index)?;
        self.find(date + days, hour)
    }
}

fn plant(rng: &mut TestRng) -> (SchedulingSnapshot, Hours) {
    let step = [1, -1][rng.random_range(0..2_usize)];
    let change = rng
        .random_bool(0.7)
        .then(|| (rng.random_range(2..8_i64), step));
    let hours = Hours::new(-rng.random_range(0..20_i64) * HOUR, change);
    let local_days = hours.local_days();
    let horizon = local_days[10].end_at.0;
    let mut b = SnapshotBuilder::default();
    b.config(Direction::Forward, MaterialConstraintMode::On, horizon);
    let sites = ["west", "east", "north"];
    for site in sites {
        let mut days = Vec::new();
        let mut shifts = Vec::new();
        for day in &local_days {
            if rng.random_bool(0.3) {
                continue;
            }
            let (start, end) = (day.start_at.0, day.end_at.0);
            days.push((start, end, start + rng.random_range(0..12_i64) * HOUR));
            let from = (start + rng.random_range(0..10_i64) * HOUR).max(0);
            let to = end.min(horizon);
            if from < to {
                shifts.push((from, to));
            }
        }
        b.site_day_table(site, &days);
        let calendar = b.calendar(site, &shifts);
        b.normal_week(&calendar, 5 * 8 * 3600);
        b.resource(site, &calendar);
    }
    let end = horizon / HOUR;
    // Edges run from earlier to later nodes, so there is no cycle.
    let mut nodes: Vec<NodeKey> = Vec::new();
    let mut edges = Vec::new();
    for i in 0..rng.random_range(4..10_usize) {
        let mut added: Vec<NodeKey> = Vec::new();
        if rng.random_bool(0.5) {
            let route: Vec<_> = (1..=rng.random_range(1..=2))
                .map(|line| {
                    let site = ExtKey(sites[rng.random_range(0..3_usize)].into());
                    let seconds = rng.random_range(0..20_u64) * 3600;
                    let run = RunDuration::FixedSeconds(seconds);
                    operation(
                        &format!("op-{line}"),
                        line,
                        ResourceSelector::Specific(site),
                        run,
                    )
                })
                .collect();
            let due = rng.random_range(24..end) * HOUR;
            let names: Vec<_> = route.iter().map(|op| op.op_id.0.clone()).collect();
            let order = b.order(&format!("order-{i}"), due, route);
            added.extend(names.iter().map(|name| op_key(&order, name).into()));
        } else {
            let src = rng.random_range(0..3_usize);
            let dst = (src + rng.random_range(1..3_usize)) % 3;
            let pair = [&ExtKey(sites[src].into()), &ExtKey(sites[dst].into())];
            let planned = rng.random_range(-24..end / 2) * HOUR;
            let due = planned + rng.random_range(0..120_i64) * HOUR;
            let days = rng.random_range(0..4_u32);
            added.push(
                b.transfer(&format!("transfer-{i}"), pair, planned, days, due)
                    .into(),
            );
        }
        for to in &added {
            for from in &nodes {
                if rng.random_bool(0.25) {
                    let lag = if rng.random_bool(0.3) {
                        EdgeLag::WallSeconds(rng.random_range(0..30_u64) * 3600)
                    } else {
                        EdgeLag::WorkingDays {
                            site_day_table_id: ExtKey(sites[rng.random_range(0..3_usize)].into()),
                            days: rng.random_range(0..3_u32),
                        }
                    };
                    edges.push((from.clone(), to.clone(), lag));
                }
            }
        }
        nodes.extend(added);
    }
    for (from, to, lag) in edges {
        b.edge(from, to, lag);
    }
    let mut s = b.build();
    s.local_days = local_days;
    let mut material = || match rng.random_range(0..20_u32) {
        0 => MaterialStatus::UnknownBlocked,
        1..=6 => MaterialStatus::ReadyAt(SchedTime(rng.random_range(-10..end) * HOUR)),
        _ => MaterialStatus::NotRequired,
    };
    for op in s.orders.iter_mut().flat_map(|o| &mut o.operations) {
        op.material_status = material();
    }
    for t in &mut s.transfers {
        t.material_status = material();
    }
    for t in &mut s.transfers {
        if rng.random_bool(0.1) {
            t.planned_dispatch_at = None;
        }
    }
    if rng.random_bool(0.2) {
        s.config.material_mode = MaterialConstraintMode::Off;
    }
    (s, hours)
}

fn days_of<'a>(s: &'a SchedulingSnapshot, site: &ExtKey) -> &'a [SiteWorkingDay] {
    let table = s.site_day_tables.iter().find(|t| &t.id == site);
    &table.unwrap().working_days
}

fn is_open(days: &[SiteWorkingDay], at: i64) -> bool {
    days.iter()
        .any(|d| (d.day_start_at.0..d.day_end_at.0).contains(&at))
}

fn bound(s: &SchedulingSnapshot, finish: i64, lag: &EdgeLag) -> Option<i64> {
    match lag {
        EdgeLag::WallSeconds(seconds) => finish.checked_add_unsigned(*seconds),
        EdgeLag::WorkingDays {
            site_day_table_id,
            days: 0,
        } => days_of(s, site_day_table_id)
            .iter()
            .find(|d| d.day_end_at.0 > finish)
            .map(|d| d.cutoff_at.0.max(finish)),
        EdgeLag::WorkingDays {
            site_day_table_id,
            days,
        } => days_of(s, site_day_table_id)
            .iter()
            .filter(|d| d.day_start_at.0 > finish)
            .nth(usize::try_from(days - 1).unwrap())
            .map(|d| d.cutoff_at.0),
    }
}

/// Finds the first trip by a search over whole hours.
fn first_trip(
    s: &SchedulingSnapshot,
    hours: &Hours,
    index: usize,
    ready: i64,
) -> Option<(i64, i64)> {
    let t = &s.transfers[index];
    let src = days_of(s, &t.src_site_location_id);
    let dst = days_of(s, &t.dst_site_location_id);
    let end = hours.time(hours.dates.len());
    let mut instants = (ready..end).step_by(3600);
    if t.transit_days == 0 {
        return instants
            .find(|&at| is_open(src, at) && is_open(dst, at))
            .map(|at| (at, at));
    }
    let dispatch = instants.find(|&at| is_open(src, at))?;
    let nominal = hours.shifted(dispatch, i64::from(t.transit_days))?;
    let arrival = (nominal..end).step_by(3600).find(|&at| is_open(dst, at))?;
    Some((dispatch, arrival))
}

/// Compares every row with the earliest trip that its supplies allow.
fn check_trips(
    s: &SchedulingSnapshot,
    hours: &Hours,
    r: &SchedulingResult,
    hits: &mut BTreeMap<String, u32>,
) {
    let finish: BTreeMap<NodeKey, Option<i64>> = r
        .operations
        .iter()
        .map(|o| (o.op_key.clone().into(), o.scheduled_end_at.map(|t| t.0)))
        .chain(
            r.transfers
                .iter()
                .map(|t| (t.transfer_ref.clone().into(), t.arrival_at.map(|t| t.0))),
        )
        .collect();
    let mut hit = |event: &str| *hits.entry(event.to_owned()).or_default() += 1;
    let on = s.config.material_mode == MaterialConstraintMode::On;
    for (i, t) in s.transfers.iter().enumerate() {
        let row = r
            .transfers
            .iter()
            .find(|row| row.transfer_ref == t.transfer_ref)
            .unwrap();
        let node = NodeKey::from(t.transfer_ref.clone());
        let incoming: Vec<_> = s
            .precedence_edges
            .iter()
            .filter(|e| e.successor == node)
            .collect();
        let actual = row.dispatch_at.zip(row.arrival_at).map(|(d, a)| (d.0, a.0));
        if incoming.iter().any(|e| finish[&e.predecessor].is_none()) {
            assert_eq!(
                row.status_reason,
                Some(ExceptionType::PredecessorUnscheduled)
            );
            assert_eq!(actual, None);
            hit("blocked by a supply");
            continue;
        }
        if on && t.material_status == MaterialStatus::UnknownBlocked {
            assert_eq!(row.status_reason, Some(ExceptionType::MaterialUnavailable));
            assert_eq!(actual, None);
            hit("unknown material");
            continue;
        }
        let planned = t.planned_dispatch_at.map_or(0, |t| t.0).max(0);
        let mut ready = Some(planned);
        for edge in &incoming {
            let limit = finish[&edge.predecessor].and_then(|t| bound(s, t, &edge.lag));
            ready = ready.zip(limit).map(|(a, b)| a.max(b));
        }
        let supplied = ready;
        if on && let MaterialStatus::ReadyAt(at) = t.material_status {
            ready = ready.map(|t| t.max(at.0));
        }
        let expected = ready
            .and_then(|ready| first_trip(s, hours, i, ready))
            .filter(|trip| trip.1 <= s.config.horizon_end_at.0);
        assert_eq!(actual, expected, "{}: {t:?}", t.durable_key);
        let Some((dispatch, arrival)) = expected else {
            assert_eq!(row.status_reason, Some(ExceptionType::NoFitInHorizon));
            hit("outside the horizon");
            continue;
        };
        assert_eq!(row.late_s, (arrival - t.due_at.0).max(0).unsigned_abs());
        let plan = first_trip(s, hours, i, planned);
        let delayed = t.planned_dispatch_at.is_some() && plan.is_some_and(|plan| dispatch > plan.0);
        assert_eq!(row.status_reason.is_some(), row.late_s > 0 || delayed);
        if delayed && row.late_s == 0 {
            // Parts count only if the dispatch is earlier without them.
            let free = supplied.and_then(|at| first_trip(s, hours, i, at));
            let reason = if free.is_some_and(|free| free.0 < dispatch) {
                ExceptionType::MaterialDelayed
            } else {
                ExceptionType::PredecessorDelayed
            };
            assert_eq!(row.status_reason, Some(reason));
        }
        let late = r.exceptions.iter().any(|e| {
            e.exception_type == ExceptionType::LateFinish
                && e.transfer_ref.as_ref() == Some(&t.transfer_ref)
        });
        assert_eq!(late, row.late_s > 0);
        if late {
            hit("late");
        } else if delayed {
            hit("delayed but on time");
        }
        if t.transit_days == 0 {
            hit("zero transit days");
        }
        if incoming
            .iter()
            .any(|e| matches!(e.predecessor, NodeKey::Transfer(_)))
        {
            hit("two transfers in a row");
        }
        let transit = i64::from(t.transit_days) * 24 * HOUR;
        if hours
            .shifted(dispatch, i64::from(t.transit_days))
            .is_some_and(|at| at - dispatch != transit)
        {
            hit("transit across a clock change");
        }
    }
}

#[test]
fn test_15_random_plants_follow_every_transfer_rule() -> Result<(), SchedError> {
    let mut hits = BTreeMap::new();
    for case in 0..CASES {
        let mut seed = [0; 32];
        seed[..4].copy_from_slice(&case.to_le_bytes());
        let mut rng = TestRng::from_seed(RngAlgorithm::ChaCha, &seed);
        let (mut s, hours) = plant(&mut rng);
        let forward = check_shuffle_and_replacement(s.clone(), seed)?;
        check_trips(&s, &hours, &forward, &mut hits);
        s.config.direction = Direction::Backward;
        let backward = check_shuffle_and_replacement(s.clone(), seed)?;
        assert_eq!(backward.transfers, forward.transfers, "case {case}");
        s.config.direction = Direction::Forward;
        s.config.capacity_mode = CapacityMode::Finite;
        for policy in [
            PriorityPolicy::DueDate,
            PriorityPolicy::PriorityDueDate,
            PriorityPolicy::CriticalRatio,
            PriorityPolicy::LatestStart,
        ] {
            s.config.priority_policy = policy;
            let finite = check_shuffle_and_replacement(s.clone(), seed)?;
            check_trips(&s, &hours, &finite, &mut hits);
        }
    }
    eprintln!("{CASES} plants: {hits:?}");
    for event in [
        "blocked by a supply",
        "unknown material",
        "outside the horizon",
        "late",
        "delayed but on time",
        "zero transit days",
        "two transfers in a row",
        "transit across a clock change",
    ] {
        assert!(
            hits.get(event).is_some_and(|n| *n >= 20),
            "too few cases with {event}: {hits:?}"
        );
    }
    Ok(())
}

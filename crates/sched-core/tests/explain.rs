//! Reasons, gaps and late sales of the finite schedule.
#![expect(
    clippy::unwrap_used,
    reason = "Each test names every row that it reads."
)]

mod common;
#[path = "explain/random.rs"]
mod random;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use sched_core::explain::{
    Center, ExplainContext, ExplainLimits, Explanation, Gap, GapSeconds, Holder, HolderKey,
    HolderSums, Reason, Sale, SaleSupply, SavedSums, StartReason,
};
use sched_core::fixture::{SnapshotBuilder, op_key, operation};
use sched_core::material::{PartDates, PartItem, Supply};
use sched_core::{
    CapacityMode, Direction, EdgeLag, ExceptionType, ExtKey, MaterialConstraintMode,
    MaterialStatus, NodeKey, OrderRef, PriorityPolicy, ResourceSelector, RunDuration, SchedError,
    SchedOperation, SchedTime, SchedulingResult, SchedulingSnapshot, SiteWorkingDay, TransferRef,
    schedule, schedule_explained, verify_schedule,
};

const HOUR: i64 = 3600;
const H: u64 = 3600;

/// Owned inputs of an explanation.
#[derive(Debug, Clone, Default)]
struct Facts {
    parts: BTreeMap<NodeKey, PartDates>,
    ejected_supplies: BTreeMap<NodeKey, BTreeSet<String>>,
    ejected: BTreeMap<Supply, String>,
    sales: Vec<Sale>,
    goods_processing: BTreeMap<TransferRef, EdgeLag>,
    receiving_days: BTreeMap<ExtKey, Vec<SiteWorkingDay>>,
    limits: ExplainLimits,
}

impl Facts {
    fn explain(
        &self,
        snapshot: &SchedulingSnapshot,
    ) -> Result<(SchedulingResult, Explanation), SchedError> {
        let (result, explanation) = schedule_explained(
            snapshot,
            &ExplainContext {
                parts: &self.parts,
                ejected_supplies: &self.ejected_supplies,
                ejected: &self.ejected,
                sales: &self.sales,
                goods_processing: &self.goods_processing,
                receiving_days: &self.receiving_days,
                limits: self.limits,
            },
        )?;
        verify_schedule(snapshot, &result)?;
        assert_eq!(schedule(snapshot)?, result);
        Ok((result, explanation))
    }

    /// Adds a part and the material status that belongs to it.
    fn part(
        &mut self,
        snapshot: &mut SchedulingSnapshot,
        node: impl Into<NodeKey>,
        item: &str,
        at: Option<i64>,
    ) {
        let node = node.into();
        let status = match &node {
            NodeKey::Operation(key) => snapshot
                .orders
                .iter_mut()
                .filter(|o| o.order_ref == key.order_ref)
                .flat_map(|o| &mut o.operations)
                .find(|op| op.op_id == key.op_id)
                .map(|op| &mut op.material_status),
            NodeKey::Transfer(id) => snapshot
                .transfers
                .iter_mut()
                .find(|t| t.transfer_ref == *id)
                .map(|t| &mut t.material_status),
        };
        let status = status.unwrap();
        *status = match (*status, at) {
            (MaterialStatus::UnknownBlocked, _) | (_, None) => MaterialStatus::UnknownBlocked,
            (MaterialStatus::NotRequired, Some(at)) => MaterialStatus::ReadyAt(SchedTime(at)),
            (MaterialStatus::ReadyAt(old), Some(at)) => {
                MaterialStatus::ReadyAt(old.max(SchedTime(at)))
            }
        };
        let item = PartItem {
            number: item.into(),
            id: ExtKey(item.into()),
        };
        let dates = self.parts.entry(node).or_default();
        dates.insert(Arc::new(item), at.map(SchedTime));
    }

    fn sale(&mut self, supplies: impl IntoIterator<Item = (Supply, i64)>) {
        let supplies = supplies.into_iter().map(|(supply, need)| SaleSupply {
            supply,
            need_end_at: SchedTime(need),
        });
        self.sales.push(Sale {
            supplies: supplies.collect(),
        });
    }
}

/// Seconds from Monday at 06:00 to an hour of a day.
fn at(day: i64, hour: i64) -> i64 {
    (day * 24 + hour - 6) * HOUR
}

/// Opens stations Monday to Friday from 06:00 to 22:00, with one load bucket for each day.
fn week(names: &[&str]) -> (SnapshotBuilder, Vec<ResourceSelector>) {
    let mut b = SnapshotBuilder::default();
    b.config(Direction::Forward, MaterialConstraintMode::On, at(4, 22));
    b.finite(PriorityPolicy::DueDate);
    let shifts: Vec<_> = (0..5).map(|day| (at(day, 6), at(day, 22))).collect();
    let calendar = b.calendar("shifts", &shifts);
    b.normal_week(&calendar, 80 * 3600);
    for day in 0..5 {
        let (start, end) = (at(day, 0).max(0), at(day + 1, 0).min(at(4, 22)));
        b.bucket(
            ["Mon", "Tue", "Wed", "Thu", "Fri"][usize::try_from(day).unwrap()],
            start,
            end,
        );
    }
    let stations = names
        .iter()
        .map(|name| ResourceSelector::Specific(b.resource(name, &calendar)))
        .collect();
    (b, stations)
}

fn job(line: i32, station: &ResourceSelector, hours: u64) -> SchedOperation {
    let run = RunDuration::FixedSeconds(hours * H);
    operation(&format!("op{line}"), line, station.clone(), run)
}

fn only(order: &OrderRef) -> NodeKey {
    op_key(order, "op1").into()
}

/// The plant of the design, with stations M0, M1 and M2.
fn example() -> (SchedulingSnapshot, Facts) {
    let (mut b, m) = week(&["M0", "M1", "M2"]);
    let [o, p, q, s1, s2, t] = [
        ("O", 0, 14, at(1, 0)),
        ("P", 1, 10, at(1, 0)),
        ("Q", 1, 8, at(2, 0)),
        ("S1", 2, 4, at(1, 0)),
        ("S2", 2, 4, at(1, 0)),
        ("T", 2, 2, at(3, 0)),
    ]
    .map(|(name, station, hours, due)| b.order(name, due, [job(1, &m[station], hours)]));
    for (from, to) in [(&o, &q), (&p, &s1), (&q, &s2), (&q, &t)] {
        b.edge(only(from), only(to), EdgeLag::WallSeconds(0));
    }
    let mut snapshot = b.build();
    let mut facts = Facts::default();
    facts.part(&mut snapshot, only(&p), "X", Some(at(0, 12)));
    facts.sale([(Supply::Order(s1), at(1, 0))]);
    facts.sale([(Supply::Order(s2), at(1, 0))]);
    facts.sale([(Supply::Order(t), at(3, 0))]);
    (snapshot, facts)
}

/// Positions of the operations in the example.
const P: usize = 1;
const Q: usize = 2;
const S1: usize = 3;
const S2: usize = 4;
const T: usize = 5;

fn placed(
    reason: Reason,
    holder: Option<usize>,
    [ready, first, improved]: [i64; 3],
    [wait, gain]: [u64; 2],
    late_sale: bool,
) -> StartReason {
    StartReason {
        reason,
        holder: holder.map(Holder::Operation),
        ready_at: Some(SchedTime(ready)),
        first_start_at: Some(SchedTime(first)),
        wait_s: Some(wait * H),
        improved_start_at: Some(SchedTime(improved)),
        gain_s: Some(gain * H),
        holder_due_later: Some(false),
        late_sale,
    }
}

#[test]
fn example_gives_each_start_its_last_condition() -> Result<(), SchedError> {
    let (snapshot, facts) = example();
    let (result, e) = facts.explain(&snapshot)?;
    let starts: Vec<_> = result
        .operations
        .iter()
        .map(|op| op.scheduled_start_at.unwrap().0)
        .collect();
    let expected = [
        at(0, 6),
        at(0, 12),
        at(1, 6),
        at(1, 6),
        at(1, 14),
        at(1, 18),
    ];
    assert_eq!(starts, expected);
    let supplied = Reason::SupplyingOrder;
    let mut p = placed(
        Reason::Part,
        None,
        [at(0, 12), at(0, 12), at(0, 6)],
        [0, 6],
        true,
    );
    p.holder = Some(Holder::Part(0));
    assert_eq!(
        e.operations,
        [
            placed(Reason::ScheduleStart, None, [0, 0, 0], [0, 0], false),
            p,
            placed(
                Reason::Station,
                Some(P),
                [at(0, 20), at(0, 20), at(0, 20)],
                [2, 2],
                true
            ),
            placed(
                supplied,
                Some(P),
                [at(0, 22), at(1, 6), at(0, 6)],
                [0, 16],
                true
            ),
            placed(
                supplied,
                Some(Q),
                [at(1, 14), at(1, 14), at(1, 10)],
                [0, 4],
                true
            ),
            placed(
                Reason::Station,
                Some(S2),
                [at(1, 14), at(1, 14), at(1, 14)],
                [4, 4],
                false
            ),
        ]
    );
    assert_eq!(e.parts[0].item.number, "X");
    assert_eq!(e.parts[0].site_location_id, ExtKey("site".into()));
    Ok(())
}

fn gap(
    station: usize,
    [start, end]: [i64; 2],
    open: u64,
    reason: Reason,
    next: Option<usize>,
    before_late_sale: bool,
) -> Gap {
    Gap {
        station,
        start_at: SchedTime(start),
        end_at: SchedTime(end),
        open_s: open * H,
        reason,
        next,
        before_late_sale,
    }
}

#[test]
fn example_gives_each_gap_its_reason() -> Result<(), SchedError> {
    let (snapshot, facts) = example();
    let (_, e) = facts.explain(&snapshot)?;
    let end = at(4, 22);
    let supplied = Reason::SupplyingOrder;
    assert_eq!(
        e.gaps,
        [
            gap(0, [at(0, 20), end], 66, Reason::NoMoreWork, None, false),
            gap(1, [0, at(0, 12)], 6, Reason::Part, Some(P), true),
            gap(1, [at(1, 14), end], 56, Reason::NoMoreWork, None, false),
            gap(2, [0, at(1, 6)], 16, supplied, Some(S1), true),
            gap(2, [at(1, 10), at(1, 14)], 4, supplied, Some(S2), true),
            gap(2, [at(1, 20), end], 50, Reason::NoMoreWork, None, false),
        ]
    );
    Ok(())
}

/// Late sales, late hours, late days and the hours of gap_s, gap_path_s and gap_late_s.
type Row = (HolderKey, [u64; 6]);

fn rows(holders: &[HolderSums]) -> Vec<Row> {
    let hours = |seconds: u64| {
        assert_eq!(seconds % H, 0);
        seconds / H
    };
    holders
        .iter()
        .filter(|h| !matches!(h.holder, HolderKey::Center(_)))
        .map(|h| {
            let values = [
                h.late.sales,
                hours(h.late.seconds),
                h.late.days,
                hours(h.gap_s.unwrap()),
                hours(h.gap_path_s),
                hours(h.gap_late_s),
            ];
            (h.holder.clone(), values)
        })
        .collect()
}

fn order(name: &str) -> HolderKey {
    HolderKey::Order(OrderRef::WorkOrder(ExtKey(name.into())))
}

#[test]
fn example_sums_late_sales_and_gaps_behind_each_holder() -> Result<(), SchedError> {
    let (snapshot, facts) = example();
    let (_, e) = facts.explain(&snapshot)?;
    let p = [2, 28, 2, 16, 20, 20];
    let q = [1, 18, 1, 4, 4, 4];
    let s2 = [1, 18, 1, 0, 0, 0];
    let s1 = [1, 10, 1, 0, 0, 0];
    assert_eq!(
        rows(&e.holders),
        [
            (HolderKey::Part(0), [2, 28, 2, 6, 26, 26]),
            (order("P"), p),
            (order("Q"), q),
            (order("S1"), s1),
            (order("S2"), s2),
            (HolderKey::Operation(P), p),
            (HolderKey::Operation(Q), q),
            (HolderKey::Operation(S1), s1),
            (HolderKey::Operation(S2), s2),
        ]
    );
    let counts = [
        e.counts.parts,
        e.counts.orders,
        e.counts.operations,
        e.counts.transfers,
    ];
    assert_eq!(counts, [1, 4, 4, 0]);
    let sales: Vec<_> = e
        .sales
        .iter()
        .map(|s| {
            (
                s.last,
                s.times.map(|t| (t.usable_at.0, t.late_s, t.late_days)),
            )
        })
        .collect();
    let last = |index| Some(Holder::Operation(index));
    assert_eq!(
        sales,
        [
            (last(S1), Some((at(1, 10), 10 * H, 1))),
            (last(S2), Some((at(1, 18), 18 * H, 1))),
            (last(T), Some((at(1, 20), 0, 0))),
        ]
    );
    Ok(())
}

#[test]
fn a_limit_keeps_the_largest_holders_and_counts_all() -> Result<(), SchedError> {
    let (snapshot, mut facts) = example();
    facts.limits.holders_per_type = 1;
    let (_, e) = facts.explain(&snapshot)?;
    let kept: Vec<_> = rows(&e.holders).into_iter().map(|row| row.0).collect();
    assert_eq!(
        kept,
        [HolderKey::Part(0), order("P"), HolderKey::Operation(P)]
    );
    // Each work center has its row.
    assert_eq!((e.holders.len(), e.counts.work_centers), (6, 3));
    assert_eq!(e.counts.orders, 4);
    assert_eq!(e.counts.operations, 4);
    Ok(())
}

#[test]
fn example_divides_the_hours_of_each_center_and_day() -> Result<(), SchedError> {
    let (snapshot, facts) = example();
    let (_, e) = facts.explain(&snapshot)?;
    let names: Vec<_> = e.centers.iter().map(center_name).collect();
    assert_eq!(names, ["M0", "M1", "M2"]);
    let day = |center: usize, bucket: &str| {
        let mut days = e.center_days.iter();
        days.find(|d| d.center == center && d.bucket_id.0 == bucket)
            .unwrap()
            .clone()
    };
    assert_eq!(e.center_days.len(), 15);
    let monday = day(1, "Mon");
    assert_eq!(
        [monday.open_s, monday.run_s, monday.wait_s, monday.gaps.part],
        [16, 10, 2, 6].map(|h| h * H)
    );
    assert_eq!((monday.late_sales, monday.late_days), (1, 1));
    let monday = day(2, "Mon");
    assert_eq!(
        monday.gaps,
        GapSeconds {
            supplying_order: 16 * H,
            ..GapSeconds::default()
        }
    );
    let tuesday = day(2, "Tue");
    assert_eq!(
        [tuesday.run_s, tuesday.wait_s, tuesday.gaps.no_more_work],
        [10, 4, 2].map(|h| h * H)
    );
    assert_eq!(tuesday.gaps.supplying_order, 4 * H);
    // The sale of T waits here, but it is on time.
    assert_eq!((tuesday.late_sales, tuesday.late_days), (0, 0));
    Ok(())
}

/// Late sales, late days, gap_path_s and gap_late_s of each work center by name.
fn center_rows(e: &Explanation) -> Vec<(&str, [u64; 4])> {
    let rows = e.holders.iter().filter_map(|h| {
        let HolderKey::Center(index) = h.holder else {
            return None;
        };
        assert_eq!(
            (h.own, h.unscheduled_sales, h.gap_s, h.saved),
            (None, None, None, None)
        );
        let values = [
            h.late.sales,
            h.late.days,
            h.gap_path_s / H,
            h.gap_late_s / H,
        ];
        Some((center_name(&e.centers[index]), values))
    });
    rows.collect()
}

#[test]
fn example_gives_each_center_its_gaps_elsewhere() -> Result<(), SchedError> {
    let (snapshot, facts) = example();
    let (_, e) = facts.explain(&snapshot)?;
    // Q waits at M1, so the gap before S2 counts there.
    let expected = [("M1", [1, 1, 4, 4]), ("M0", [0; 4]), ("M2", [0; 4])];
    assert_eq!(center_rows(&e), expected);
    Ok(())
}

/// Own and other late days, and the saved hours and days of both.
type Shares = (HolderKey, [u64; 2], Option<[u64; 4]>);

fn shares(e: &Explanation) -> Vec<Shares> {
    let holders = e.holders.iter().filter(|h| h.own.is_some());
    holders
        .map(|h| {
            let own = h.own.unwrap().days;
            let saved = h.saved.map(|s| {
                [
                    s.own.seconds / H,
                    s.own.days,
                    s.other.seconds / H,
                    s.other.days,
                ]
            });
            (h.holder.clone(), [own, h.late.days - own], saved)
        })
        .collect()
}

#[test]
fn example_divides_own_and_other_sales_and_saves_their_delay() -> Result<(), SchedError> {
    let (snapshot, facts) = example();
    let (_, e) = facts.explain(&snapshot)?;
    assert_eq!(
        shares(&e),
        [
            (HolderKey::Part(0), [1, 1], Some([10, 1, 2, 0])),
            (order("P"), [1, 1], Some([10, 1, 2, 0])),
            (order("Q"), [1, 0], Some([4, 0, 0, 0])),
            (order("S1"), [1, 0], Some([10, 1, 0, 0])),
            (order("S2"), [1, 0], Some([4, 0, 0, 0])),
            (HolderKey::Operation(P), [1, 1], None),
            (HolderKey::Operation(Q), [1, 0], None),
            (HolderKey::Operation(S1), [1, 0], None),
            (HolderKey::Operation(S2), [1, 0], None),
        ]
    );
    let pairs: Vec<_> = e
        .holder_sales
        .iter()
        .map(|p| (p.holder, p.sale, p.own, p.saved.map(|s| s.seconds / H)))
        .collect();
    assert_eq!(
        pairs,
        [
            (0, 0, true, Some(10)),
            (0, 1, false, Some(2)),
            (1, 0, true, Some(10)),
            (1, 1, false, Some(2)),
            (2, 1, true, Some(4)),
            (3, 0, true, Some(10)),
            (4, 1, true, Some(4)),
        ]
    );
    Ok(())
}

#[test]
fn a_limit_of_work_leaves_later_holders_without_a_saved_value() -> Result<(), SchedError> {
    let (snapshot, mut facts) = example();
    let (_, complete) = facts.explain(&snapshot)?;
    let count = |e: &Explanation| e.holders.iter().filter(|h| h.saved.is_some()).count();
    assert_eq!(count(&complete), 5);
    let mut seen = Vec::new();
    for limit in 0..40 {
        facts.limits.recalculated = limit;
        let (_, e) = facts.explain(&snapshot)?;
        let known = count(&e);
        assert_eq!(e.saved_stopped, known < 5, "limit {limit}");
        // The first holders keep their complete values, and no later one has a value.
        for (index, (holder, all)) in e.holders.iter().zip(&complete.holders).enumerate() {
            let expected = all.saved.filter(|_| index < known);
            assert_eq!(holder.saved, expected, "limit {limit}, holder {index}");
        }
        assert_eq!(e.holder_sales.len(), complete.holder_sales.len());
        for (pair, all) in e.holder_sales.iter().zip(&complete.holder_sales) {
            assert_eq!(pair.saved, all.saved.filter(|_| pair.holder < known));
        }
        seen.push(known);
    }
    assert_eq!((seen[0], seen[39]), (0, 5));
    assert!(seen.is_sorted());

    facts.limits = ExplainLimits {
        saved_holders: 1,
        ..ExplainLimits::default()
    };
    let (_, e) = facts.explain(&snapshot)?;
    let saved = e.holders.iter().filter(|h| h.saved.is_some());
    let saved: Vec<_> = saved.map(|h| h.holder.clone()).collect();
    assert_eq!(saved, [HolderKey::Part(0), order("P")]);
    Ok(())
}

/// Orders without a place and late orders, each with its own number of sales or days late.
fn open_and_late(open: usize, late: usize) -> (SchedulingSnapshot, Facts) {
    let names: Vec<_> = (0..late).map(|n| format!("station {n}")).collect();
    let names: Vec<_> = names.iter().map(String::as_str).collect();
    let (mut b, m) = week(&names);
    let mut facts = Facts::default();
    for n in 0..open {
        // The week has 80 hours. The first order has the most sales.
        let lost = b.order(&format!("open {n}"), at(1, 0), [job(1, &m[0], 100)]);
        for _ in n..open {
            facts.sale([(Supply::Order(lost.clone()), at(1, 0))]);
        }
    }
    for (n, station) in (0..).zip(&m) {
        // The first order is the least late one.
        let sold = b.order(&format!("late {n}"), at(1, 0), [job(1, station, 1)]);
        facts.sale([(Supply::Order(sold), at(-n, 0))]);
    }
    (b.build(), facts)
}

#[test]
fn orders_with_late_sales_and_without_a_date_share_the_saved_values() -> Result<(), SchedError> {
    for (open, late, expected) in [
        (4, 4, ["late 2", "late 3", "open 0", "open 1"]),
        (1, 4, ["late 1", "late 2", "late 3", "open 0"]),
        (4, 1, ["late 0", "open 0", "open 1", "open 2"]),
    ] {
        let (snapshot, mut facts) = open_and_late(open, late);
        facts.limits.saved_holders = 4;
        let names = |e: &Explanation, saved: bool| {
            let rows = e.holders.iter().filter(|h| h.saved.is_some() || !saved);
            let mut names: Vec<_> = rows
                .filter_map(|h| match &h.holder {
                    HolderKey::Order(OrderRef::WorkOrder(id)) => Some(id.0.clone()),
                    _ => None,
                })
                .collect();
            names.sort_unstable();
            names
        };
        let (_, e) = facts.explain(&snapshot)?;
        assert_eq!(names(&e, true), expected);
        assert_eq!(names(&e, false).len(), open + late);
        // The rows still start with the most sales without a date.
        let first = &e.holders[0];
        assert_eq!(first.holder, order("open 0"));
        assert!(
            e.holder_sales
                .is_sorted_by_key(|row| (row.holder, row.sale))
        );
        for row in &e.holder_sales {
            assert!(e.holders[row.holder].saved.is_some());
            assert_eq!(row.saved.is_some(), e.sales[row.sale].times.is_some());
        }

        // The same rule decides which rows are kept at all.
        facts.limits.holders_per_type = 4;
        let (_, e) = facts.explain(&snapshot)?;
        assert_eq!(names(&e, false), expected);
        assert_eq!(names(&e, true), expected);
        assert_eq!(e.counts.orders, open + late);
        assert_eq!(e.holders[0].holder, order("open 0"));
    }
    Ok(())
}

#[test]
fn facts_for_the_explanation_change_no_schedule() -> Result<(), SchedError> {
    let urgent = urgent_job_waits_two_days(PriorityPolicy::LatestStart);
    for (snapshot, facts) in [example(), urgent, two_waits_in_a_row()] {
        let plain = schedule(&snapshot)?;
        assert_eq!(Facts::default().explain(&snapshot)?.0, plain);
        assert_eq!(facts.explain(&snapshot)?.0, plain);
    }
    Ok(())
}

fn center_name(center: &Center) -> &str {
    match center {
        Center::Group(id) | Center::Resource(id) => &id.0,
    }
}

#[test]
fn equal_times_follow_the_order_of_the_reasons() -> Result<(), SchedError> {
    // Each case removes the reason that won before.
    for case in 0..6 {
        let (mut b, m) = week(&["a", "b", "c", "d"]);
        let west = b.site_day_table("west", &[(at(0, 0), at(5, 0), at(0, 6))]);
        let east = b.site_day_table("east", &[(at(0, 0), at(5, 0), at(0, 6))]);
        b.local_days(6);
        // Both suppliers end at 08:00. The transfer arrives at once.
        let made = b.order("made", at(4, 0), [job(1, &m[0], 2)]);
        let also = b.order("also", at(4, 0), [job(1, &m[1], 2)]);
        let trip = b.transfer("trip", [&west, &east], at(0, 8), 0, at(4, 0));
        let work = b.order("work", at(4, 0), [job(1, &m[2], 2), job(2, &m[3], 1)]);
        let last = op_key(&work, "op2");
        if case < 2 {
            b.edge(trip, last.clone(), EdgeLag::WallSeconds(0));
        }
        if case < 3 {
            b.edge(only(&made), last.clone(), EdgeLag::WallSeconds(0));
            b.edge(only(&also), last.clone(), EdgeLag::WallSeconds(0));
        }
        let mut s = b.build();
        // The transfer needs days that start with its sites.
        for (day, start) in s.local_days.iter_mut().zip(0..) {
            day.start_at = SchedTime(at(start, 0));
            day.end_at = SchedTime(at(start + 1, 0));
        }
        for table in &mut s.site_day_tables {
            table.working_days = s
                .local_days
                .iter()
                .map(|day| SiteWorkingDay {
                    day_start_at: day.start_at,
                    day_end_at: day.end_at,
                    cutoff_at: day.start_at,
                })
                .collect();
        }
        let mut facts = Facts::default();
        if case == 0 {
            facts.part(&mut s, last.clone(), "bolt", Some(at(0, 8)));
            facts.part(&mut s, last.clone(), "axle", Some(at(0, 8)));
        }
        let order = s.orders.iter_mut().find(|o| o.order_ref == work).unwrap();
        order.earliest_start_at = (case == 4).then_some(SchedTime(0));
        let (result, e) = facts.explain(&s)?;
        let index = result
            .operations
            .iter()
            .position(|o| o.op_key == last)
            .unwrap();
        let row = &e.operations[index];
        let (reason, holder) = match case {
            0 => (Reason::Part, Some(Holder::Part(0))),
            1 => (Reason::Transfer, Some(Holder::Transfer(0))),
            2 => (Reason::SupplyingOrder, Some(Holder::Operation(0))),
            _ => (
                Reason::PreviousOperation,
                Some(Holder::Operation(index - 1)),
            ),
        };
        assert_eq!((row.reason, row.holder), (reason, holder), "case {case}");
        // Another condition has the same time.
        let gain = if case < 3 { 0 } else { 2 * H };
        assert_eq!(row.gain_s, Some(gain), "case {case}");
        let first = &e.operations[index - 1];
        let start = if case == 4 {
            Reason::ReleaseDate
        } else {
            Reason::ScheduleStart
        };
        assert_eq!((first.reason, first.holder), (start, None), "case {case}");
        if case == 0 {
            assert_eq!(e.parts[0].item.number, "axle");
        }
    }
    Ok(())
}

#[test]
fn a_later_release_date_holds_without_a_holder() -> Result<(), SchedError> {
    let (mut b, m) = week(&["a"]);
    b.order("work", at(4, 0), [job(1, &m[0], 2)]);
    let mut s = b.build();
    s.orders[0].earliest_start_at = Some(SchedTime(at(1, 0)));
    let (_, e) = Facts::default().explain(&s)?;
    let expected = placed(
        Reason::ReleaseDate,
        None,
        [at(1, 0), at(1, 6), at(0, 6)],
        [0, 16],
        false,
    );
    assert_eq!(e.operations, [expected]);
    assert_eq!(e.gaps[0].reason, Reason::ReleaseDate);
    assert!(rows(&e.holders).is_empty());
    Ok(())
}

#[test]
fn a_part_at_the_start_of_the_schedule_holds_nothing() -> Result<(), SchedError> {
    let (mut b, m) = week(&["a"]);
    let work = b.order("work", at(4, 0), [job(1, &m[0], 2)]);
    let mut s = b.build();
    let mut facts = Facts::default();
    s.orders[0].operations[0].material_status = MaterialStatus::ReadyAt(SchedTime(0));
    let (_, e) = facts.explain(&s)?;
    assert_eq!(e.operations[0].reason, Reason::ScheduleStart);
    // The caller can leave out the item of a later date.
    s.orders[0].operations[0].material_status = MaterialStatus::ReadyAt(SchedTime(HOUR));
    let (_, e) = facts.explain(&s)?;
    assert_eq!(
        (e.operations[0].reason, e.operations[0].holder),
        (Reason::Part, None)
    );
    assert_eq!(e.operations[0].gain_s, Some(H));
    // Without material checks the date has no effect.
    facts.part(&mut s, only(&work), "bolt", Some(HOUR));
    s.config.material_mode = MaterialConstraintMode::Off;
    let (_, e) = facts.explain(&s)?;
    assert_eq!(e.operations[0].reason, Reason::ScheduleStart);
    assert!(e.parts.is_empty());
    Ok(())
}

#[test]
fn the_last_job_that_moved_the_start_is_the_holder() -> Result<(), SchedError> {
    let (mut b, m) = week(&["a"]);
    // A ends at 20:00 and B at 21:00. The setup of four hours is ready at 18:00 and
    // does not fit after 20:00, so only A moves it to the next morning.
    b.order("A", at(0, 20), [job(1, &m[0], 14)]);
    b.order("B", at(0, 21), [job(1, &m[0], 1)]);
    let mut setup = job(1, &m[0], 1);
    setup.base_setup_s = 4 * H;
    b.order("C", at(1, 12), [setup]);
    let mut s = b.build();
    s.orders[2].earliest_start_at = Some(SchedTime(at(0, 18)));
    let (_, e) = Facts::default().explain(&s)?;
    let c = &e.operations[2];
    assert_eq!(
        (c.reason, c.holder),
        (Reason::Station, Some(Holder::Operation(0)))
    );
    assert_eq!(c.first_start_at, Some(SchedTime(at(0, 18))));
    assert_eq!(c.wait_s, Some(4 * H));
    // The last open hour of Monday is too short for the setup.
    assert_eq!(
        e.gaps[0],
        gap(
            0,
            [at(0, 21), at(1, 6)],
            1,
            Reason::DoesNotFit,
            Some(2),
            false
        )
    );
    Ok(())
}

#[test]
fn work_that_fills_a_gap_later_is_never_the_holder() -> Result<(), SchedError> {
    let (mut b, m) = week(&["a", "b"]);
    // A keeps the station until 12:00. C starts then and holds D. B is due last and
    // fills the gap before A, so nothing waits for it.
    let a = b.order("A", at(1, 0), [job(1, &m[0], 4)]);
    b.order("B", at(4, 0), [job(1, &m[0], 2)]);
    b.order("C", at(2, 0), [job(1, &m[0], 3)]);
    let mut s = b.build();
    s.orders[0].earliest_start_at = Some(SchedTime(at(0, 8)));
    s.orders[2].earliest_start_at = Some(SchedTime(at(0, 7)));
    let (result, e) = Facts::default().explain(&s)?;
    assert_eq!(result.operations[1].scheduled_start_at, Some(SchedTime(0)));
    assert_eq!(result.operations[0].op_key, op_key(&a, "op1"));
    assert_eq!(e.operations[1].reason, Reason::ScheduleStart);
    let c = &e.operations[2];
    assert_eq!(
        (c.reason, c.holder),
        (Reason::Station, Some(Holder::Operation(0)))
    );
    assert_eq!(c.wait_s, Some(5 * H));
    assert_eq!(e.operations[0].reason, Reason::ReleaseDate);
    // B stands before A on the station, and the order of the work stays.
    assert_eq!(e.operations[0].improved_start_at, Some(SchedTime(at(0, 8))));
    assert_eq!(e.operations[0].gain_s, Some(0));
    Ok(())
}

#[test]
fn later_work_in_front_of_the_holder_changes_nothing() -> Result<(), SchedError> {
    let (mut b, m) = week(&["a"]);
    b.order("A", at(1, 0), [job(1, &m[0], 2)]);
    let mut setup = job(1, &m[0], 1);
    setup.base_setup_s = 4 * H;
    b.order("B", at(2, 0), [setup]);
    b.order("C", at(3, 0), [job(1, &m[0], 2)]);
    let mut s = b.build();
    for (order, hour) in s.orders.iter_mut().zip([20, 17, 17]) {
        order.earliest_start_at = Some(SchedTime(at(0, hour)));
    }
    let (result, e) = Facts::default().explain(&s)?;
    assert_eq!(
        result.operations[2].scheduled_start_at,
        Some(SchedTime(at(0, 17)))
    );
    // The setup of B does not fit after C either. But C came later, and A moved B.
    let b = &e.operations[1];
    assert_eq!(
        (b.reason, b.holder),
        (Reason::Station, Some(Holder::Operation(0)))
    );
    assert_eq!(
        (b.first_start_at, b.wait_s),
        (Some(SchedTime(at(0, 17))), Some(5 * H))
    );
    Ok(())
}

/// Work center W1 of the design. The less urgent job A goes first.
fn urgent_job_waits_two_days(policy: PriorityPolicy) -> (SchedulingSnapshot, Facts) {
    let (mut b, m) = week(&["W1"]);
    b.finite(policy);
    b.order("A", at(3, 0), [job(1, &m[0], 32)]);
    let sold = b.order("B", at(2, 0), [job(1, &m[0], 8)]);
    let mut facts = Facts::default();
    facts.sale([(Supply::Order(sold), at(2, 0))]);
    (b.build(), facts)
}

#[test]
fn a_wait_counts_its_hours_each_day_and_its_late_sale_once() -> Result<(), SchedError> {
    let (snapshot, facts) = urgent_job_waits_two_days(PriorityPolicy::CriticalRatio);
    let (_, e) = facts.explain(&snapshot)?;
    // The latest start of A is before that of B: 66 - 32 * 2.1 h against 42 - 8 * 2.1 h.
    let (snapshot, facts) = urgent_job_waits_two_days(PriorityPolicy::LatestStart);
    assert_eq!(facts.explain(&snapshot)?.1, e);
    let row = &e.operations[1];
    assert_eq!((row.reason, row.wait_s), (Reason::Station, Some(32 * H)));
    assert_eq!(row.holder, Some(Holder::Operation(0)));
    assert_eq!(row.holder_due_later, Some(true));
    assert_eq!(e.sales[0].times.unwrap().late_s, 14 * H);
    // Without the other job, B ends on Monday at 14:00.
    let other = |hours: u64, days: u64| Some([0, 0, hours, days]);
    assert_eq!(
        shares(&e)[..2],
        [
            (order("A"), [0, 1], other(14, 1)),
            (order("B"), [1, 0], Some([14, 1, 0, 0]))
        ]
    );
    assert_eq!(center_rows(&e), [("W1", [1, 1, 0, 0])]);
    let days: Vec<_> = e
        .center_days
        .iter()
        .map(|d| (d.wait_s / H, d.late_sales, d.late_days))
        .collect();
    assert_eq!(
        days,
        [(16, 1, 1), (16, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0)]
    );
    Ok(())
}

#[test]
fn an_order_without_a_due_time_counts_as_later_than_each_dated_one() -> Result<(), SchedError> {
    // The due time of the undated job is the end of the schedule on Friday, and the other
    // job is due on the Tuesday after it.
    for (policy, first, later) in [
        (PriorityPolicy::DueDate, "undated", true),
        (PriorityPolicy::LatestStart, "dated", false),
    ] {
        let (mut b, m) = week(&["a"]);
        b.finite(policy);
        b.order("dated", at(8, 0), [job(1, &m[0], 4)]);
        b.order("undated", at(4, 22), [job(1, &m[0], 4)]);
        let mut s = b.build();
        s.orders[1].without_due_time = true;
        let (result, e) = Facts::default().explain(&s)?;
        let waits = e.operations.iter().find(|o| o.reason == Reason::Station);
        let waits = waits.unwrap();
        let Some(Holder::Operation(holder)) = waits.holder else {
            unreachable!("a wait has an operation as its holder");
        };
        let holder = &result.operations[holder].op_key.order_ref;
        assert_eq!(*holder, OrderRef::WorkOrder(ExtKey(first.into())));
        assert_eq!(waits.holder_due_later, Some(later), "{policy:?}");
    }
    Ok(())
}

#[test]
fn a_gap_with_two_reasons_gives_two_rows() -> Result<(), SchedError> {
    let (mut b, m) = week(&["a"]);
    let mut op = job(1, &m[0], 1);
    op.base_setup_s = 4 * H;
    b.order("work", at(4, 0), [op]);
    let mut s = b.build();
    s.orders[0].earliest_start_at = Some(SchedTime(at(0, 20)));
    let (_, e) = Facts::default().explain(&s)?;
    assert_eq!(
        e.gaps[..2],
        [
            gap(0, [0, at(0, 20)], 14, Reason::ReleaseDate, Some(0), false),
            gap(
                0,
                [at(0, 20), at(1, 6)],
                2,
                Reason::DoesNotFit,
                Some(0),
                false
            ),
        ]
    );
    // A setup that does not fit before closing is not a wait.
    assert_eq!(e.operations[0].wait_s, Some(0));
    Ok(())
}

#[test]
fn held_time_lies_between_setup_and_run() -> Result<(), SchedError> {
    let (mut b, m) = week(&["a", "idle"]);
    let mut op = job(1, &m[0], 10);
    op.base_setup_s = 10 * H;
    op.run_interruptible = false;
    b.order("work", at(4, 0), [op]);
    let s = b.build();
    let (_, e) = Facts::default().explain(&s)?;
    // The run of ten hours does not fit after the setup on Monday.
    let monday = &e.center_days[0];
    assert_eq!(
        [monday.setup_s, monday.run_s, monday.held_s, monday.open_s],
        [10, 0, 6, 16].map(|h| h * H)
    );
    assert_eq!(e.center_days[1].run_s, 10 * H);
    // A station without work has one gap over all nights.
    let idle: Vec<_> = e.gaps.iter().filter(|g| g.station == 1).cloned().collect();
    assert_eq!(
        idle,
        [gap(1, [0, at(4, 22)], 80, Reason::NoMoreWork, None, false)]
    );
    Ok(())
}

#[test]
fn a_gap_spans_a_closed_weekend() -> Result<(), SchedError> {
    let mut b = SnapshotBuilder::default();
    b.config(Direction::Forward, MaterialConstraintMode::On, at(8, 0));
    b.finite(PriorityPolicy::DueDate);
    let open: Vec<_> = [0, 7].map(|day| (at(day, 6), at(day, 22))).into();
    let calendar = b.calendar("shifts", &open);
    let machine = ResourceSelector::Specific(b.resource("a", &calendar));
    b.bucket("all", 0, at(8, 0));
    b.order("work", at(9, 0), [job(1, &machine, 1)]);
    let mut s = b.build();
    s.orders[0].earliest_start_at = Some(SchedTime(at(7, 8)));
    let (_, e) = Facts::default().explain(&s)?;
    assert_eq!(
        e.gaps[0],
        gap(0, [0, at(7, 8)], 18, Reason::ReleaseDate, Some(0), false)
    );
    Ok(())
}

#[test]
fn an_order_two_times_on_a_path_counts_one_time() -> Result<(), SchedError> {
    let (mut b, m) = week(&["a", "b"]);
    // Job B waits for step 2 of A, which waits for step 1 of A.
    let a = b.order("A", at(1, 0), [job(1, &m[0], 4), job(2, &m[1], 4)]);
    let sold = b.order("B", at(1, 0), [job(1, &m[0], 4)]);
    b.edge(op_key(&a, "op2"), only(&sold), EdgeLag::WallSeconds(0));
    let mut facts = Facts::default();
    facts.sale([(Supply::Order(sold), at(0, 8))]);
    let (_, e) = facts.explain(&b.build())?;
    let holders = rows(&e.holders);
    // The gap on b waits for step 1. The gap on a waits for step 2.
    assert_eq!(holders[0], (order("A"), [1, 10, 1, 8, 8, 8]));
    assert_eq!(holders[2], (HolderKey::Operation(0), [1, 10, 1, 4, 8, 8]));
    assert_eq!(holders[3], (HolderKey::Operation(1), [1, 10, 1, 4, 4, 4]));
    Ok(())
}

/// Job 3 waits for job 2 from Tuesday on, and job 2 for job 1 from Monday on.
fn two_waits_in_a_row() -> (SchedulingSnapshot, Facts) {
    let (mut b, _) = week(&[]);
    let shifts = ExtKey("shifts".into());
    let members = [b.resource("a", &shifts), b.resource("b", &shifts)];
    let named = ResourceSelector::Specific(members[0].clone());
    b.group("both", &members);
    b.order("1", at(1, 0), [job(1, &named, 20)]);
    b.order("2", at(2, 0), [job(1, &named, 8)]);
    let sold = b.order("3", at(3, 0), [job(1, &named, 8)]);
    let mut facts = Facts::default();
    facts.sale([(Supply::Order(sold), at(2, 0))]);
    let mut s = b.build();
    s.orders[2].earliest_start_at = Some(SchedTime(at(1, 0)));
    (s, facts)
}

#[test]
fn two_waits_at_one_center_count_on_both_days() -> Result<(), SchedError> {
    let (snapshot, facts) = two_waits_in_a_row();
    let (_, e) = facts.explain(&snapshot)?;
    let waits: Vec<_> = e.operations.iter().map(|o| o.wait_s.unwrap() / H).collect();
    assert_eq!(waits, [0, 20, 12]);
    let names: Vec<_> = e.centers.iter().map(center_name).collect();
    // Station b belongs only to its group. An operation names station a.
    assert_eq!(names, ["both", "a"]);
    let late: Vec<_> = e
        .center_days
        .iter()
        .filter(|d| d.late_sales > 0)
        .map(|d| (d.center, d.bucket_id.0.as_str(), d.late_sales, d.late_days))
        .collect();
    let days = [
        (0, "Mon", 1, 1),
        (0, "Tue", 1, 1),
        (1, "Mon", 1, 1),
        (1, "Tue", 1, 1),
    ];
    assert_eq!(late, days);
    // The sale counts one time in the complete schedule.
    assert_eq!(
        center_rows(&e),
        [("both", [1, 1, 0, 0]), ("a", [1, 1, 0, 0])]
    );
    let [monday, tuesday] = &e.center_days[..2] else {
        unreachable!("the week has five days");
    };
    assert_eq!([monday.open_s, monday.wait_s], [32 * H, 16 * H]);
    assert_eq!([tuesday.open_s, tuesday.wait_s], [32 * H, 16 * H]);
    Ok(())
}

#[test]
fn work_without_a_place_names_its_reason() -> Result<(), SchedError> {
    let (mut b, m) = week(&["a"]);
    let empty = b.group("empty", &[]);
    let [lost, ejected, _, nowhere] = [
        ("lost", job(1, &m[0], 1)),
        ("ejected", job(1, &m[0], 1)),
        ("long", job(1, &m[0], 100)),
        ("nowhere", job(1, &empty, 1)),
    ]
    .map(|(name, op)| b.order(name, at(1, 0), [op]));
    let user = b.order("user", at(1, 0), [job(1, &m[0], 1)]);
    for from in [&nowhere, &lost] {
        b.edge(only(from), only(&user), EdgeLag::WallSeconds(0));
    }
    let mut s = b.build();
    let mut facts = Facts::default();
    let bad = Supply::Order(OrderRef::PlannedOrder(ExtKey("bad".into())));
    for (order, item) in [(&lost, "zinc"), (&lost, "axle"), (&ejected, "axle")] {
        facts.part(&mut s, only(order), item, None);
    }
    facts.ejected.insert(bad.clone(), "planned:bad".into());
    let names = BTreeSet::from(["planned:bad".to_owned()]);
    facts.ejected_supplies.insert(only(&ejected), names);
    let (_, e) = facts.explain(&s)?;
    let found: Vec<_> = e.operations.iter().map(|o| (o.reason, o.holder)).collect();
    // The operations follow the names: ejected, long, lost, nowhere, user.
    assert_eq!(
        found,
        [
            (
                Reason::Unplaced(ExceptionType::MaterialUnavailable),
                Some(Holder::Ejected(0))
            ),
            (Reason::Unplaced(ExceptionType::NoFitInHorizon), None),
            (
                Reason::Unplaced(ExceptionType::MaterialUnavailable),
                Some(Holder::Part(0))
            ),
            (Reason::Unplaced(ExceptionType::NoQualifiedResource), None),
            (
                Reason::Unplaced(ExceptionType::PredecessorUnscheduled),
                Some(Holder::Operation(2))
            ),
        ]
    );
    assert_eq!(e.ejected, [bad]);
    assert_eq!(e.parts[0].item.number, "axle");
    let row = &e.operations[0];
    assert_eq!((row.ready_at, row.wait_s, row.gain_s), (None, None, None));
    // Only gaps before placed work have a holder.
    assert!(rows(&e.holders).is_empty());
    Ok(())
}

#[test]
fn a_sale_without_a_time_starts_at_the_first_open_supply() -> Result<(), SchedError> {
    let (mut b, m) = week(&["a"]);
    let good = b.order("good", at(1, 0), [job(1, &m[0], 1)]);
    let long = b.order("long", at(1, 0), [job(1, &m[0], 100)]);
    let supply = |order: &OrderRef| Supply::Order(order.clone());
    let unknown = Supply::Order(OrderRef::WorkOrder(ExtKey("closed".into())));
    let bad = Supply::Transfer(TransferRef::PlannedOrder(ExtKey("bad".into())));
    let mut facts = Facts::default();
    facts
        .ejected
        .insert(bad.clone(), "planned_transfer:bad".into());
    let day = at(0, 0);
    facts.sale([
        (unknown.clone(), day),
        (bad.clone(), day),
        (supply(&good), day),
        (supply(&long), day),
    ]);
    facts.sale([(unknown.clone(), day), (bad, day)]);
    facts.sale([(unknown, day)]);
    let (_, e) = facts.explain(&b.build())?;
    let found: Vec<_> = e
        .sales
        .iter()
        .map(|s| (s.supply, s.last, s.times))
        .collect();
    assert_eq!(
        found,
        [
            (3, Some(Holder::Operation(1)), None),
            (1, Some(Holder::Ejected(0)), None),
            (0, None, None),
        ]
    );
    assert!(!e.operations[1].late_sale);
    // The ejected transfer and the order without a place each hold one sale.
    let holders: Vec<_> = e
        .holders
        .iter()
        .filter(|h| h.unscheduled_sales.is_some())
        .map(|h| (h.holder.clone(), h.unscheduled_sales, h.late.sales, h.saved))
        .collect();
    let lost = HolderKey::Transfer(TransferRef::PlannedOrder(ExtKey("bad".into())));
    assert_eq!(
        holders,
        [
            (order("long"), Some(1), 0, Some(SavedSums::default())),
            (HolderKey::Operation(1), Some(1), 0, None),
            (lost, Some(1), 0, None),
        ]
    );
    let pairs: Vec<_> = e
        .holder_sales
        .iter()
        .map(|p| (p.sale, p.own, p.saved))
        .collect();
    assert_eq!(pairs, [(0, true, None)]);
    Ok(())
}

#[test]
fn the_release_with_the_largest_delay_decides() -> Result<(), SchedError> {
    let (mut b, m) = week(&["a"]);
    let [first, second] =
        ["first", "second"].map(|name| b.order(name, at(1, 0), [job(1, &m[0], 4)]));
    let mut facts = Facts::default();
    // The first release misses 08:00 by two hours. The second one misses 13:00 by one.
    facts.sale([
        (Supply::Order(second), at(0, 13)),
        (Supply::Order(first), at(0, 8)),
    ]);
    let (_, e) = facts.explain(&b.build())?;
    let sale = &e.sales[0];
    assert_eq!((sale.supply, sale.last), (1, Some(Holder::Operation(0))));
    assert_eq!(sale.times.unwrap().late_s, 2 * H);
    // Midnight itself is on time.
    let mut facts = Facts::default();
    let (mut b, m) = week(&["a"]);
    let work = b.order("work", at(1, 0), [job(1, &m[0], 4)]);
    facts.sale([(Supply::Order(work), at(0, 10))]);
    let (_, e) = facts.explain(&b.build())?;
    assert_eq!(e.sales[0].times.unwrap().late_days, 0);
    assert!(rows(&e.holders).is_empty());
    Ok(())
}

#[test]
fn an_explanation_needs_finite_capacity_days_and_supplies() {
    let (mut snapshot, mut facts) = example();
    facts.sales.push(Sale::default());
    let error = facts.explain(&snapshot).unwrap_err();
    assert!(error.is_invalid_snapshot());
    facts.sales.clear();
    let days = snapshot.load_buckets.clone();
    snapshot.load_buckets.remove(2);
    assert!(facts.explain(&snapshot).unwrap_err().is_invalid_snapshot());
    snapshot.load_buckets = days;
    snapshot.config.capacity_mode = CapacityMode::Infinite;
    let error = facts.explain(&snapshot).unwrap_err();
    assert!(error.is_unsupported_feature());
}

#[test]
fn shared_sale() -> Result<(), SchedError> {
    let (mut b, m) = week(&["M"]);
    let o = b.order("make", at(1, 0), [job(1, &m[0], 1)]);
    let mut s = b.build();
    let mut p = sched_core::shared::Pool::new("part");
    p.output(only(&o), 1.into(), Some(EdgeLag::WallSeconds(3600)));
    p.receipt("buy", 1.into(), SchedTime(30000), None);
    p.sales.push((SchedTime(0), 0, 0, 2.into()));
    s.pools.push(p);
    let mut facts = Facts::default();
    facts.sale([(Supply::Inventory, 10000)]);
    let (_, e) = facts.explain(&s)?;
    assert_eq!(e.sales[0].times.unwrap().usable_at, SchedTime(30000));
    assert_eq!(e.sales[0].last, None);
    Ok(())
}
#[test]
fn shared_production_sale() -> Result<(), SchedError> {
    let (mut b, m) = week(&["M"]);
    let o = b.order("make", at(1, 0), [job(1, &m[0], 1)]);
    let mut s = b.build();
    let mut p = sched_core::shared::Pool::new("part");
    p.output(only(&o), 1.into(), Some(EdgeLag::WallSeconds(3600)));
    p.sales.push((SchedTime(0), 0, 0, 1.into()));
    s.pools.push(p);
    let mut facts = Facts::default();
    facts.sale([(Supply::Inventory, 10000)]);
    let (_, e) = facts.explain(&s)?;
    assert_eq!(e.sales[0].times.unwrap().usable_at, SchedTime(3600));
    Ok(())
}

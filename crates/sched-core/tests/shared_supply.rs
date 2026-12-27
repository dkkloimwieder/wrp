//! Shared material in finite schedules.
use sched_core::{
    fixture::{SnapshotBuilder, op_key, operation},
    shared::*,
    *,
};

fn node(name: &str) -> NodeKey {
    NodeKey::Operation(op_key(&OrderRef::WorkOrder(ExtKey(name.into())), name))
}
fn plant(count: u32) -> SchedulingSnapshot {
    let mut b = SnapshotBuilder::default();
    b.config(Direction::Forward, MaterialConstraintMode::On, 20000);
    b.finite(PriorityPolicy::LatestStart);
    let cal = b.calendar("open", &[(0, 20000)]);
    for i in 0..count {
        let n = format!("J{i:04}");
        let machine = b.resource(&n, &cal);
        b.order(
            &n,
            100 + i64::from(i),
            [operation(
                &n,
                1,
                ResourceSelector::Specific(machine),
                RunDuration::FixedSeconds(1),
            )],
        );
    }
    b.build()
}
fn pair(day: i64, links: SupplyLinks, hard: bool) -> SchedulingSnapshot {
    let mut s = plant(2);
    use sched_core::material::{Consumer, MaterialContext, MaterialRow, Supply, resolve};
    let link = |i: usize, supply, ready_at| MaterialRow {
        consumer: Consumer::Order(s.orders[i].order_ref.clone(), None),
        line: String::new(),
        item: None,
        growth: None,
        lot: None,
        lot_operation: None,
        has_unassigned: Some(false),
        supply,
        uncertain: false,
        ready_at,
    };
    let mut rows = vec![link(0, Supply::External, Some(SchedTime(day)))];
    let mut pool = Pool::new("shaft");
    if links.fixed(hard) {
        rows.push(link(0, Supply::Inventory, None));
    } else {
        pool.receipt("stock", 4.into(), SchedTime(0), None);
        pool.need(node("J0000"), 4.into(), SchedTime(1));
    }
    if links.fixed(false) {
        rows.push(link(1, Supply::External, Some(SchedTime(10))));
    } else {
        pool.receipt("purchase", 4.into(), SchedTime(10), None);
        pool.need(node("J0001"), 4.into(), SchedTime(1));
        s.pools.push(pool);
    }
    resolve(
        &mut s,
        rows,
        &MaterialContext {
            scope: Default::default(),
            started: &Default::default(),
            ejected: &Default::default(),
        },
    );
    s
}
fn starts(s: &SchedulingSnapshot) -> Result<Vec<Option<i64>>, SchedError> {
    let r = schedule(s)?;
    verify_schedule(s, &r)?;
    Ok(r.operations
        .iter()
        .map(|o| o.scheduled_start_at.map(|t| t.0))
        .collect())
}
#[test]
fn a_later_part() -> Result<(), SchedError> {
    assert_eq!(
        starts(&pair(12, SupplyLinks::Shared, false))?,
        [Some(12), Some(0)]
    );
    Ok(())
}
#[test]
fn b_earlier_part() -> Result<(), SchedError> {
    assert_eq!(
        starts(&pair(6, SupplyLinks::Shared, false))?,
        [Some(6), Some(10)]
    );
    Ok(())
}
#[test]
fn c_fixed() -> Result<(), SchedError> {
    assert_eq!(
        starts(&pair(12, SupplyLinks::Fixed, false))?,
        [Some(12), Some(10)]
    );
    Ok(())
}
#[test]
fn d_reserved() -> Result<(), SchedError> {
    for links in [SupplyLinks::Shared, SupplyLinks::Fixed] {
        assert_eq!(starts(&pair(12, links, true))?, [Some(12), Some(10)]);
    }
    Ok(())
}
#[test]
fn e_short() -> Result<(), SchedError> {
    let mut s = pair(0, SupplyLinks::Shared, false);
    s.pools[0].receipts.pop();
    assert_eq!(starts(&s)?, [Some(0), None]);
    assert!(
        schedule(&s)?
            .exceptions
            .iter()
            .any(|e| e.exception_type == ExceptionType::MaterialUnavailable
                && e.reason.contains("shaft")
                && e.reason.contains('4'))
    );
    Ok(())
}
#[test]
fn f_late_shaft() -> Result<(), SchedError> {
    let mut s = pair(0, SupplyLinks::Shared, false);
    let p = &mut s.pools[0];
    p.receipts.pop();
    p.needs.pop();
    p.output(node("J0001"), 4.into(), None);
    s.orders[1].earliest_start_at = Some(SchedTime(103));
    assert_eq!(starts(&s)?, [Some(0), Some(103)]);
    s.pools[0].receipts.clear();
    assert_eq!(starts(&s)?, [Some(104), Some(103)]);
    Ok(())
}
#[test]
fn g_random() -> Result<(), SchedError> {
    use proptest::{
        prelude::RngExt,
        test_runner::{RngAlgorithm, TestRng},
    };
    let mut rng = TestRng::from_seed(RngAlgorithm::ChaCha, &[1; 32]);
    for _ in 0..200 {
        let mut s = plant(rng.random_range(2..16));
        for item in ["shaft", "gear"] {
            let mut p = Pool::new(item);
            for i in 0..s.orders.len() {
                let qty = rng.random_range(1_i32..10).into();
                p.need(
                    node(&format!("J{i:04}")),
                    qty,
                    SchedTime(rng.random_range(0..30)),
                );
                p.receipt("purchase", qty, SchedTime(rng.random_range(0..30)), None);
            }
            s.pools.push(p);
        }
        assert!(starts(&s)?.iter().all(Option::is_some));
        assert_eq!(schedule(&s)?, schedule(&s)?);
    }
    Ok(())
}
#[test]
fn broken() -> Result<(), SchedError> {
    let mut s = pair(12, SupplyLinks::Shared, false);
    let r = schedule(&s)?;
    s.pools[0].receipts[0].last = Some(SchedTime(-1));
    assert!(verify_schedule(&s, &r).is_err());
    s.pools[0].receipts.remove(0);
    assert!(verify_schedule(&s, &r).is_err());
    assert!(verify_schedule(&pair(12, SupplyLinks::Fixed, false), &r).is_err());
    Ok(())
}

#[test]
#[ignore = "release timing"]
fn speed() -> Result<(), SchedError> {
    let mut s = plant(3000);
    for i in 0..100 {
        let mut pool = Pool::new("part");
        for j in 0..30 {
            pool.receipt("order", 1.into(), SchedTime(j), None);
            pool.need(node(&format!("J{:04}", i * 30 + j)), 1.into(), SchedTime(j));
        }
        s.pools.push(pool);
    }
    let start = std::time::Instant::now();
    for _ in 0..10 {
        std::hint::black_box(schedule(&s)?);
    }
    println!("{:?}", start.elapsed() / 10);
    Ok(())
}

#[test]
fn calendar_misses_expiring_stock() -> Result<(), SchedError> {
    let mut s = pair(0, SupplyLinks::Shared, false);
    s.calendars[0].intervals[0].start_at = SchedTime(5);
    s.pools[0].receipts[0].last = Some(SchedTime(4));
    assert_eq!(starts(&s)?, [Some(10), None]);
    Ok(())
}

#[test]
fn waiting_for_an_earlier_step() -> Result<(), SchedError> {
    for (finish, second) in [(6, 10), (12, 0)] {
        let mut s = plant(3);
        s.pools = pair(0, SupplyLinks::Shared, false).pools;
        s.orders[2].earliest_start_at = Some(SchedTime(finish - 1));
        s.precedence_edges.push(PrecedenceEdge {
            predecessor: node("J0002"),
            successor: node("J0000"),
            lag: EdgeLag::WallSeconds(0),
        });
        assert_eq!(starts(&s)?, [Some(finish), Some(second), Some(finish - 1)]);
    }
    Ok(())
}

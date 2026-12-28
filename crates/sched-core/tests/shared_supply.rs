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
        pool.need(node("J0000"), 4.into());
    }
    if links.fixed(false) {
        rows.push(link(1, Supply::External, Some(SchedTime(10))));
    } else {
        pool.receipt("purchase", 4.into(), SchedTime(10), None);
        pool.need(node("J0001"), 4.into());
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
                p.need(node(&format!("J{i:04}")), qty);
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
            pool.need(node(&format!("J{:04}", i * 30 + j)), 1.into());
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
    for finish in [6, 12] {
        let mut s = plant(3);
        s.pools = pair(0, SupplyLinks::Shared, false).pools;
        s.orders[2].earliest_start_at = Some(SchedTime(finish - 1));
        s.precedence_edges.push(PrecedenceEdge {
            predecessor: node("J0002"),
            successor: node("J0000"),
            lag: EdgeLag::WallSeconds(0),
        });
        assert_eq!(
            starts(&s)?,
            [Some(finish.max(10)), Some(0), Some(finish - 1)]
        );
    }
    Ok(())
}

#[test]
fn maker_wakes_waiting_job() -> Result<(), SchedError> {
    let mut s = plant(3);
    let mut x = Pool::new("x");
    x.need(node("J0000"), 1.into());
    x.output(node("J0002"), 1.into(), None);
    let mut y = Pool::new("y");
    y.receipt("stock", 1.into(), SchedTime(0), None);
    y.need(node("J0001"), 2.into());
    y.need(node("J0002"), 1.into());
    s.pools = vec![x, y];
    assert_eq!(starts(&s)?, [Some(1), None, Some(0)]);
    Ok(())
}
#[test]
fn expiry_machine() -> Result<(), SchedError> {
    let mut b = SnapshotBuilder::default();
    b.config(Direction::Forward, MaterialConstraintMode::On, 100);
    b.finite(PriorityPolicy::DueDate);
    let a = b.calendar("a", &[(0, 1), (10, 20)]);
    let c = b.calendar("c", &[(2, 20)]);
    let machines = [b.resource("a", &a), b.resource("c", &c)];
    let group = b.group("both", &machines);
    b.order(
        "job",
        15,
        [operation("job", 1, group, RunDuration::FixedSeconds(2))],
    );
    let mut s = b.build();
    let mut p = Pool::new("part");
    p.receipt("lot", 1.into(), SchedTime(0), Some(SchedTime(1)));
    p.need(node("job"), 1.into());
    s.pools.push(p);
    assert_eq!(starts(&s)?, [Some(0)]);
    Ok(())
}
fn chain() -> SchedulingSnapshot {
    let mut s = plant(3);
    s.pools = pair(0, SupplyLinks::Shared, false).pools;
    s.precedence_edges.push(PrecedenceEdge {
        predecessor: node("J0002"),
        successor: node("J0000"),
        lag: EdgeLag::WallSeconds(0),
    });
    s
}
#[test]
fn common_start() -> Result<(), SchedError> {
    let mut s = chain();
    for (item, date) in [("y", 12), ("z", 5)] {
        let mut p = Pool::new(item);
        if item == "y" {
            p.receipt("lot", 1.into(), SchedTime(0), Some(SchedTime(2)));
        }
        p.receipt("order", 1.into(), SchedTime(date), None);
        p.need(node("J0000"), 1.into());
        s.pools.push(p);
    }
    assert_eq!(starts(&s)?[1], Some(0));
    s.pools.reverse();
    assert_eq!(starts(&s)?[1], Some(0));
    Ok(())
}
#[test]
fn earlier_material() -> Result<(), SchedError> {
    let mut s = chain();
    let mut p = Pool::new("y");
    p.receipt("order", 1.into(), SchedTime(12), None);
    p.need(node("J0002"), 1.into());
    s.pools.push(p);
    assert_eq!(starts(&s)?[1], Some(0));
    Ok(())
}
#[test]
fn order_scope_expiry() -> Result<(), SchedError> {
    let mut s = plant(1);
    let mut step = s.orders[0].operations[0].clone();
    step.op_id = ExtKey("second".into());
    step.line_number = 2;
    step.durable_key = "second".into();
    s.orders[0].operations.push(step.clone());
    let nodes = Nodes::new(
        &s,
        &material::MaterialContext {
            scope: material::MaterialScope::Order,
            started: &Default::default(),
            ejected: &Default::default(),
        },
    );
    let mut p = Pool::new("part");
    p.receipt("lot", 1.into(), SchedTime(5), Some(SchedTime(5)));
    if let Some(k) = nodes.consumer(material::Consumer::Order(
        s.orders[0].order_ref.clone(),
        Some(step.op_id),
    )) {
        nodes.need(&mut p, k, 1.into());
    }
    s.pools.push(p);
    assert_eq!(starts(&s)?, [Some(5), None]);
    Ok(())
}
#[test]
fn purchase_reason() -> Result<(), SchedError> {
    let mut s = pair(0, SupplyLinks::Shared, false);
    s.pools[0].receipts.remove(0);
    s.pools[0].receipts[0].at = SchedTime(120);
    let r = schedule(&s)?;
    assert_eq!(
        r.operations[0].status_reason,
        Some(ExceptionType::MaterialDelayed)
    );
    verify_schedule(&s, &r)
}
#[test]
#[ignore = "release timing"]
fn large_pools() -> Result<(), SchedError> {
    for n in [5000, 2000] {
        let mut s = plant(n);
        let mut p = Pool::new("part");
        for j in 0..n {
            let t = SchedTime(i64::from(j));
            p.need(node(&format!("J{j:04}")), 1.into());
            if n == 2000 {
                p.receipt("lot", 1.into(), t, Some(SchedTime(t.0 + 10)));
                s.orders[usize::try_from(j).unwrap_or_default()].earliest_start_at = Some(t);
            }
        }
        s.pools.push(p);
        let start = std::time::Instant::now();
        let r = schedule(&s)?;
        println!("{n} {:?}", start.elapsed());
        assert!(start.elapsed().as_secs() < 1);
        assert_eq!(
            r.operations
                .iter()
                .filter(|o| o.scheduled_start_at.is_some())
                .count(),
            if n == 2000 { 2000 } else { 0 }
        );
    }
    Ok(())
}

#[test]
fn order_starts_before_another_job_uses_stock() -> Result<(), SchedError> {
    let mut s = plant(2);
    s.orders[1].earliest_start_at = Some(SchedTime(3));
    let mut step = s.orders[0].operations[0].clone();
    step.line_number = 2;
    step.op_id = ExtKey("later".into());
    step.durable_key = "later".into();
    step.material_status = MaterialStatus::ReadyAt(SchedTime(6));
    s.orders[0].operations.push(step);
    let mut p = Pool::new("part");
    p.receipt("stock", 1.into(), SchedTime(0), None);
    p.receipt("purchase", 1.into(), SchedTime(5), None);
    let later = NodeKey::Operation(op_key(&s.orders[0].order_ref, "later"));
    let nodes = Nodes::new(
        &s,
        &material::MaterialContext {
            scope: material::MaterialScope::Order,
            started: &Default::default(),
            ejected: &Default::default(),
        },
    );
    nodes.need(&mut p, later, 1.into());
    p.need(node("J0001"), 1.into());
    s.pools.push(p);
    assert_eq!(starts(&s)?, [Some(0), Some(6), Some(3)]);
    Ok(())
}

#[test]
fn order_scope_takes_the_parts_of_the_second_step_at_the_first() -> Result<(), SchedError> {
    use material::MaterialScope::{Operation, Order};
    for (scope, second_job) in [(Operation, 3), (Order, 5)] {
        let mut s = plant(2);
        s.orders[1].earliest_start_at = Some(SchedTime(3));
        let mut step = s.orders[0].operations[0].clone();
        step.line_number = 2;
        step.op_id = ExtKey("later".into());
        step.durable_key = "later".into();
        step.material_status = MaterialStatus::ReadyAt(SchedTime(6));
        s.orders[0].operations.push(step);
        let nodes = Nodes::new(
            &s,
            &material::MaterialContext {
                scope,
                started: &Default::default(),
                ejected: &Default::default(),
            },
        );
        let mut p = Pool::new("part");
        p.receipt("stock", 1.into(), SchedTime(0), None);
        p.receipt("purchase", 1.into(), SchedTime(5), None);
        let later = NodeKey::Operation(op_key(&s.orders[0].order_ref, "later"));
        nodes.need(&mut p, later, 1.into());
        p.need(node("J0001"), 1.into());
        s.pools.push(p);
        assert_eq!(
            starts(&s)?,
            [Some(0), Some(6), Some(second_job)],
            "{scope:?}"
        );
    }
    Ok(())
}

#[test]
fn route_past_horizon_has_no_start_to_check() -> Result<(), SchedError> {
    let mut s = chain();
    s.pools[0].receipts.clear();
    s.precedence_edges[0].lag = EdgeLag::WallSeconds(20000);
    let result = schedule(&s)?;
    assert_eq!(
        result.operations[0].status_reason,
        Some(ExceptionType::NoFitInHorizon)
    );
    verify_schedule(&s, &result)
}

#[test]
fn waiting_for_a_maker_does_not_reserve_stock() -> Result<(), SchedError> {
    let mut s = plant(3);
    let mut x = Pool::new("x");
    x.receipt("stock", 1.into(), SchedTime(0), None);
    for k in ["J0000", "J0001"] {
        x.need(node(k), 1.into());
    }
    let mut y = Pool::new("y");
    y.need(node("J0000"), 1.into());
    y.output(node("J0002"), 1.into(), None);
    s.pools = vec![x, y];
    assert_eq!(starts(&s)?, [None, Some(0), Some(0)]);
    Ok(())
}

#[test]
fn replay_counts_simultaneous_output() -> Result<(), SchedError> {
    let mut s = plant(1);
    s.orders[0].operations[0].run_duration = RunDuration::FixedSeconds(0);
    let r = schedule(&s)?;
    let mut x = Pool::new("x");
    x.need(node("J0000"), 1.into());
    x.output(node("J0000"), 1.into(), None);
    s.pools.push(x);
    verify_schedule(&s, &r)
}

#[test]
fn lead_time_before_material() -> Result<(), SchedError> {
    let mut s = plant(1);
    s.orders[0].due_at = SchedTime(3);
    s.orders[0].operations[0].run_duration = RunDuration::FixedSeconds(5);
    let mut x = Pool::new("x");
    x.receipt("buy", 1.into(), SchedTime(1), None);
    x.need(node("J0000"), 1.into());
    s.pools.push(x);
    assert_eq!(
        schedule(&s)?.operations[0].status_reason,
        Some(ExceptionType::InsufficientLeadTime)
    );
    Ok(())
}

#[test]
fn capacity_after_timely_material() -> Result<(), SchedError> {
    let mut s = plant(2);
    s.config.priority_policy = PriorityPolicy::DueDate;
    s.orders[0].due_at = SchedTime(2);
    s.orders[0].operations[0].run_duration = RunDuration::FixedSeconds(5);
    s.orders[1].due_at = SchedTime(3);
    s.orders[1].operations[0].requirements = s.orders[0].operations[0].requirements.clone();
    let mut x = Pool::new("x");
    x.receipt("buy", 1.into(), SchedTime(1), None);
    x.need(node("J0001"), 1.into());
    s.pools.push(x);
    assert_eq!(
        schedule(&s)?.operations[1].status_reason,
        Some(ExceptionType::CapacityConstrained)
    );
    Ok(())
}

#[test]
fn replay_counts_a_later_maker_in_the_same_second() -> Result<(), SchedError> {
    let mut s = plant(2);
    for o in &mut s.orders {
        o.operations[0].run_duration = RunDuration::FixedSeconds(0);
    }
    for (a, b) in [("J0000", "J0001"), ("J0001", "J0000")] {
        let mut p = Pool::new(a);
        p.need(node(a), 1.into());
        p.output(node(b), 1.into(), None);
        s.pools.push(p);
    }
    s.pools[1].receipt("start", 1.into(), SchedTime(0), None);
    let r = schedule(&s)?;
    verify_schedule(&s, &r)?;
    s.pools[1].receipts.clear();
    verify_schedule(&s, &r)?;
    s.pools[1].needs[0].1 = 2.into();
    assert!(verify_schedule(&s, &r).is_err());
    Ok(())
}

fn sale_and_job(
    due: i64,
    need: i64,
    arrival: i64,
    qty: i32,
) -> Result<SchedulingResult, SchedError> {
    let mut s = plant(1);
    s.orders[0].due_at = SchedTime(due);
    let mut pool = Pool::new("shaft");
    pool.receipt("stock", 4.into(), SchedTime(1), None);
    pool.receipt("purchase", qty.into(), SchedTime(arrival), None);
    pool.sales.push((SchedTime(need), 0, 0, qty.into()));
    pool.need(node("J0000"), 4.into());
    s.pools.push(pool);
    let r = schedule(&s)?;
    verify_schedule(&s, &r)?;
    Ok(r)
}

#[test]
fn sale_a_before_job() -> Result<(), SchedError> {
    let r = sale_and_job(12, 3, 10, 4)?;
    assert_eq!(r.operations[0].scheduled_start_at, Some(SchedTime(10)));
    assert_eq!(r.sale_times, [(0, 0, SchedTime(3))]);
    Ok(())
}

#[test]
fn sale_b_after_job() -> Result<(), SchedError> {
    let r = sale_and_job(2, 3, 10, 4)?;
    assert_eq!(r.operations[0].scheduled_start_at, Some(SchedTime(1)));
    assert_eq!(r.sale_times, [(0, 0, SchedTime(10))]);
    Ok(())
}

#[test]
fn sale_c_waits_for_all_ten() -> Result<(), SchedError> {
    let r = sale_and_job(2, 5, 8, 10)?;
    assert_eq!(r.operations[0].scheduled_start_at, Some(SchedTime(1)));
    assert_eq!(r.sale_times, [(0, 0, SchedTime(8))]);
    Ok(())
}

#[test]
fn equal_due_dates_put_real_then_firm_then_planned_work_first() -> Result<(), SchedError> {
    let mut s = plant(3);
    let machine = s.orders[0].operations[0].requirements.clone();
    s.orders[0].order_ref = OrderRef::PlannedOrder(ExtKey("A".into()));
    s.orders[1].order_ref = OrderRef::FirmPlannedOrder(ExtKey("B".into()));
    for order in &mut s.orders {
        order.due_at = SchedTime(100);
        order.operations[0].requirements.clone_from(&machine);
    }
    assert_eq!(starts(&s)?, [Some(2), Some(1), Some(0)]);
    Ok(())
}

//! Small plans and deliberate changes to the evidence.
#[path = "common/checked_trial.rs"]
mod checked_trial;
#[path = "common/checker/mod.rs"]
pub mod checker;
use checker::{Audit, Floor, Watch};
use mrp_core::{
    PlanningResult, PlanningSnapshot, PoolNodeKey,
    fixture::{SnapshotBuilder, day},
    plan,
};
use rust_decimal::Decimal as Q;
use sched_core::SchedTime;
use sim_core::{
    engine::NoObserver,
    ids::JobId,
    world::{Opening, OperationRun, World},
};

fn read(s: &PlanningSnapshot, r: &PlanningResult) -> Audit {
    let mut a = Audit::default();
    a.label = "run proof trial 1".into();
    a.plan(
        s,
        r.planned_orders.iter().cloned(),
        r.requirements
            .iter()
            .map(|x| (&x.node, x.need_date, x.required_qty)),
    );
    a
}
fn clean(a: &Audit) {
    println!("baseline {:?}", a.report.info);
    assert!(a.report.examples.is_empty(), "{}", a.report.text());
}
fn fails(a: &Audit, k: &str) {
    assert!(
        a.report.counts.get(k).is_some_and(|x| x.1 > 0),
        "{k} missed: {}",
        a.report.text()
    );
}
#[test]
fn two_parts_and_transfer() -> Result<(), Box<dyn std::error::Error>> {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let wire = b.item("wire");
    let pin = b.item("pin");
    let cal = b.calendar(127);
    let site = b.site(&cal);
    let origin = b.item_at("pin", &site);
    b.buy(&wire, 1);
    b.buy(&origin, 1);
    b.transfer(&pin, &site, 1);
    let bom = b.bom(&pump);
    b.component(&bom, &wire, 2);
    b.component(&bom, &pin, 1);
    b.make(&pump, &bom, 1);
    b.sale(&pump, 4, 10);
    let mut s = b.build();
    s.sources[0].min_order_qty = 10.into();
    let r = plan(&s)?;
    clean(&read(&s, &r));
    let index = r
        .planned_orders
        .iter()
        .position(|x| x.node == pump)
        .ok_or("missing pump")?;
    let mut changed = r.clone();
    changed.planned_orders[index].quantity -= Q::ONE;
    fails(&read(&s, &changed), "M1");
    let mut changed = r.clone();
    changed.planned_orders.push(r.planned_orders[index].clone());
    fails(&read(&s, &changed), "M2");
    let mut changed = r.clone();
    changed.planned_orders[index].mrp_due_date = Some(day(11));
    fails(&read(&s, &changed), "M3");
    let mut changed = r.clone();
    changed.requirements.push(
        r.requirements
            .iter()
            .find(|x| x.node == wire)
            .ok_or("missing part")?
            .clone(),
    );
    fails(&read(&s, &changed), "M0");
    Ok(())
}
// Day, opening, orders, lots, needs, closing, safety.
fn table(
    s: &PlanningSnapshot,
    n: &PoolNodeKey,
    want: &[[i32; 7]],
) -> Result<(), Box<dyn std::error::Error>> {
    let a = read(s, &plan(s)?);
    clean(&a);
    let rows = &a.rows[n];
    assert_eq!(rows.len(), want.len());
    for (r, &[d, o, e, p, u, c, f]) in rows.iter().zip(want) {
        assert_eq!(r.day, day(d));
        assert_eq!(
            [
                r.opening,
                r.open,
                r.planned,
                r.needs.iter().sum(),
                r.closing,
                r.safety
            ],
            [o, e, p, u, c, f].map(Q::from)
        );
    }
    Ok(())
}
#[test]
fn tolerance() -> Result<(), Box<dyn std::error::Error>> {
    let mut b = SnapshotBuilder::default();
    let n = b.item("bolt");
    b.buy(&n, 0);
    b.po(&n, 16, 6);
    b.sale(&n, 12, 10);
    b.sale(&n, 16, 20);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = 4.into();
    s.open_order_tolerance_days = Some(0);
    table(
        &s,
        &n,
        &[
            [0, 0, 0, 4, 0, 4, 4],
            [6, 4, 16, 0, 0, 20, 4],
            [10, 20, 0, 0, 12, 8, 4],
            [20, 8, 0, 12, 16, 4, 4],
        ],
    )?;
    s.open_order_tolerance_days = None;
    table(
        &s,
        &n,
        &[
            [0, 0, 16, 0, 0, 16, 4],
            [10, 16, 0, 0, 12, 4, 4],
            [20, 4, 0, 16, 16, 4, 4],
        ],
    )
}
#[test]
fn minimum_and_fixed_week() -> Result<(), Box<dyn std::error::Error>> {
    let mut b = SnapshotBuilder::default();
    let n = b.item("bolt");
    b.buy(&n, 0);
    b.sale(&n, 3, 2);
    b.sale(&n, 2, 6);
    b.sale(&n, 2, 7);
    let mut s = b.build();
    s.sources[0].min_order_qty = 8.into();
    table(
        &s,
        &n,
        &[
            [0, 0, 0, 0, 0, 0, 0],
            [2, 0, 0, 8, 3, 5, 0],
            [6, 5, 0, 0, 2, 3, 0],
            [7, 3, 0, 0, 2, 1, 0],
        ],
    )?;
    s.sources[0].min_order_qty = Q::ZERO;
    s.policies[0].combine_days = 7;
    table(
        &s,
        &n,
        &[
            [0, 0, 0, 0, 0, 0, 0],
            [2, 0, 0, 5, 3, 2, 0],
            [6, 2, 0, 0, 2, 0, 0],
            [7, 0, 0, 2, 2, 0, 0],
        ],
    )
}
#[test]
fn floor_evidence() -> Result<(), Box<dyn std::error::Error>> {
    let n = SnapshotBuilder::default().item("gear");
    let w = World::new(Opening {
        stock: vec![(n.clone(), 2.into())],
        ..Default::default()
    })?;
    let watch = Watch::default();
    let mut f = Floor::new(NoObserver, watch.clone(), &w);
    let run = OperationRun {
        station: Some(sched_core::ExtKey("lathe".into())),
        start_at: SchedTime(8),
        end_at: SchedTime(10),
        setup_s: 0,
        run_s: 2,
        standard_run_s: 2,
        segments: vec![],
    };
    f.flow(&w, &n, Q::ZERO);
    f.start(&n, JobId(1), 0, &run, None);
    clean(&watch.0.borrow());
    f.flow(&w, &n, -Q::ONE);
    fails(&watch.0.borrow(), "F1");
    f.start(&n, JobId(2), 0, &run, None);
    fails(&watch.0.borrow(), "F3");
    f.start(&n, JobId(1), 1, &run, Some(10));
    fails(&watch.0.borrow(), "F4");
    watch.0.borrow_mut().quiet = true;
    watch.0.borrow_mut().scheduled_sale(0, 21);
    f.sale(&n, sim_core::ids::SaleId(0), SchedTime(20));
    fails(&watch.0.borrow(), "E1");
    Ok(())
}

#[test]
fn small_factory() -> Result<(), Box<dyn std::error::Error>> {
    let mut spec = sim_core::fixture::plant::PlantSpec::new("assembly", 12);
    spec.station("bench", "main");
    spec.buy("bolt", "main", 1);
    spec.buy("plate", "main", 1);
    spec.make(
        "hinge",
        "main",
        1,
        &[("bench", 1), ("bench", 1)],
        &[("bolt", 2, 0), ("plate", 1, 1)],
    );
    spec.sale("hinge", 1, 8);
    for release in [0, 7] {
        let mut input = spec.inputs()?;
        let policy = &mut input.settings.policies[0];
        policy.replan_days = 1;
        policy.schedule_days = Some(1);
        policy.release_days = Some(release);
        let report = checked_trial::trial(&input, "assembly".into(), None)?;
        println!("release {release} {:?}", report.info);
        assert!(report.examples.is_empty(), "{}", report.text());
        for rule in [
            "M0", "M1", "M2", "M3", "S1", "F1", "F2", "F3", "F4", "E1", "E2",
        ] {
            assert!(report.counts.contains_key(rule), "{rule} did not run");
        }
        if release == 7 {
            for rule in ["E3a", "E3b"] {
                assert!(report.counts.contains_key(rule), "{rule} did not run");
            }
        }
    }
    Ok(())
}

#[test]
fn consumed_forecast_and_reserved_stock() -> Result<(), Box<dyn std::error::Error>> {
    let mut b = SnapshotBuilder::default();
    let n = b.item("spring");
    b.buy(&n, 1);
    let sale = b.sale(&n, 10, 5);
    b.forecast(&n, 5, 2);
    b.forecast(&n, 4, 4);
    b.forecast(&n, 6, 6);
    let stock = b.hard_inventory(&n, 2);
    b.hard_allocation(&stock, &sale, 2);
    let s = b.build();
    let r = plan(&s)?;
    let a = read(&s, &r);
    clean(&a);
    let rows = &a.rows[&n];
    let first = rows
        .iter()
        .find(|x| x.day == day(5))
        .ok_or("missing sale")?;
    assert_eq!(first.planned, Q::from(8));
    assert_eq!(first.reserved, Q::from(2));
    assert_eq!(
        rows.iter().find(|x| x.day == day(6)).map(|x| x.needs[1]),
        Some(Q::from(5))
    );
    Ok(())
}

#[test]
fn phantom_sale_needs_both_parts() -> Result<(), Box<dyn std::error::Error>> {
    let mut b = SnapshotBuilder::default();
    let kit = b.item("kit");
    let a = b.item("nut");
    let c = b.item("rod");
    b.buy(&a, 1);
    b.buy(&c, 1);
    b.whole(&a);
    let bom = b.bom(&kit);
    b.component(&bom, &a, Q::new(15, 1));
    b.component(&bom, &c, 2);
    b.make(&kit, &bom, 0);
    b.sale(&kit, 3, 5);
    let mut s = b.build();
    s.policies[0].phantom = true;
    let r = plan(&s)?;
    let audit = read(&s, &r);
    clean(&audit);
    for (n, q) in [(&a, 5), (&c, 6)] {
        assert_eq!(
            audit.rows[n]
                .iter()
                .find(|x| x.day == day(5))
                .map(|x| x.needs[2]),
            Some(q.into())
        );
    }
    let mut missing = r.clone();
    missing.requirements.retain(|x| x.node != a);
    fails(&read(&s, &missing), "M0");
    Ok(())
}

#[test]
fn unexplained_stock_change() -> Result<(), Box<dyn std::error::Error>> {
    use sim_core::engine::Observer;
    let n = SnapshotBuilder::default().item("bar");
    let world = |q: i32| {
        World::new(Opening {
            stock: vec![(n.clone(), q.into())],
            ..Default::default()
        })
    };
    let watch = Watch::default();
    let mut floor = Floor::new(NoObserver, watch.clone(), &world(4)?);
    floor.planned(&world(4)?);
    clean(&watch.0.borrow());
    floor.scheduled(&world(3)?);
    fails(&watch.0.borrow(), "F1");
    Ok(())
}

#[test]
fn moved_release_and_extra_unit() {
    let mut b = SnapshotBuilder::default();
    let n = b.item("wheel");
    b.buy(&n, 1);
    b.work_order(&n, 4, 3, 4, Some(1));
    b.sale(&n, 4, 5);
    let mut s = b.build();
    s.supplies[0].mrp_dates = Some(mrp_core::MrpDates {
        start: day(3),
        due: day(4),
    });
    let mut a = Audit::default();
    a.quiet = true;
    let observe = |a: &mut Audit, s: &PlanningSnapshot| {
        a.plan(
            s,
            std::iter::empty(),
            s.demands.iter().map(|r| (&r.node, r.need_date, r.quantity)),
        )
    };
    observe(&mut a, &s);
    observe(&mut a, &s);
    clean(&a);
    s.snapshot_date = day(1);
    s.supplies[0].mrp_dates = Some(mrp_core::MrpDates {
        start: day(4),
        due: day(5),
    });
    observe(&mut a, &s);
    fails(&a, "E3a");
    let mut later = SnapshotBuilder::default();
    later.sale(&n, 7, 181);
    s.demands.extend(later.build().demands);
    s.calc_horizon_date = day(181);
    s.supplies[0].remaining_qty += Q::ONE;
    observe(&mut a, &s);
    fails(&a, "E2");
    assert!(!a.report.info.contains_key("E2 skipped plans"));
    s.demands[0].quantity += Q::ONE;
    observe(&mut a, &s);
    assert_eq!(a.report.info["E2 skipped plans"], 1);
}

#[test]
fn released_slot_moves_one_day() {
    use sched_core::{
        OperationScheduleStatus, ResourceSelector, RunDuration, ScheduledOperation,
        SchedulingResult,
        fixture::{SnapshotBuilder, op_key, operation},
    };
    use sim_core::planner::{PlanWatch, Stage};
    let mut b = SnapshotBuilder::default();
    let station = ResourceSelector::Specific(sched_core::ExtKey("press".into()));
    let order = b.order(
        "000000000001",
        200000,
        [operation("cut", 1, station, RunDuration::FixedSeconds(5))],
    );
    let s = b.build();
    let mut r = SchedulingResult {
        sale_times: vec![],
        bookings: vec![],
        exceptions: vec![],
        load_buckets: vec![],
        transfers: vec![],
        operations: vec![ScheduledOperation {
            op_key: op_key(&order, "cut"),
            scheduled_start_at: Some(SchedTime(10)),
            scheduled_end_at: Some(SchedTime(15)),
            setup_s: 0,
            run_s: 5,
            late_s: 0,
            status: OperationScheduleStatus::Scheduled,
            status_reason: None,
        }],
    };
    let w = Watch::default();
    w.0.borrow_mut().quiet = true;
    let observe = |r: &SchedulingResult| {
        w.stage(day(0), Stage::Schedule(&s));
        w.stage(day(0), Stage::Factory(r));
    };
    observe(&r);
    observe(&r);
    clean(&w.0.borrow());
    r.operations[0].scheduled_start_at = Some(SchedTime(86410));
    r.operations[0].scheduled_end_at = Some(SchedTime(86415));
    observe(&r);
    fails(&w.0.borrow(), "E3b");
}

#[test]
fn split_sale_waits_for_every_part() -> Result<(), Box<dyn std::error::Error>> {
    use sched_core::{SchedulingResult, shared::Pool};
    use sim_core::{
        ids::SaleId,
        planner::{PlanWatch, Stage},
    };
    let n = SnapshotBuilder::default().item("kit");
    let mut s = sched_core::fixture::SnapshotBuilder::default().build();
    for (i, time) in [(0, 22), (1, 11)] {
        let mut pool = Pool::new("kit");
        pool.sales.push((SchedTime(0), 0, i, Q::ONE));
        pool.receipts.push(sched_core::shared::Receipt {
            name: "stock".into(),
            at: SchedTime(time),
            qty: Q::ONE,
            last: None,
        });
        s.pools.push(pool);
    }
    let mut r = SchedulingResult {
        sale_times: vec![(0, 0, SchedTime(22)), (0, 1, SchedTime(11))],
        bookings: vec![],
        exceptions: vec![],
        load_buckets: vec![],
        transfers: vec![],
        operations: vec![],
    };
    let w = Watch::default();
    w.0.borrow_mut().quiet = true;
    let f = Floor::new(NoObserver, w.clone(), &World::new(Opening::default())?);
    let observe = |r: &SchedulingResult| {
        w.stage(day(0), Stage::Schedule(&s));
        w.stage(day(0), Stage::Factory(r));
        f.sale(&n, SaleId(0), SchedTime(22));
    };
    observe(&r);
    clean(&w.0.borrow());
    r.sale_times.pop();
    observe(&r);
    fails(&w.0.borrow(), "E1");
    Ok(())
}

#[test]
fn overdue_need_and_today_floor() -> Result<(), Box<dyn std::error::Error>> {
    let mut b = SnapshotBuilder::default();
    let n = b.item("gear");
    b.buy(&n, 0);
    b.sale(&n, 3, -2);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = 2.into();
    table(&s, &n, &[[-2, 0, 0, 3, 3, 0, 0], [0, 0, 0, 2, 0, 2, 2]])
}

#[test]
fn random_part_bounds_round_once() {
    use sim_core::settings::Range;
    let fixed = Range::normal(Q::ZERO, Q::ZERO);
    let base = Q::new(408, 2);
    assert_eq!(
        checker::part_quantity(base, Q::ZERO, true, Some(&fixed), 4.into()),
        5.into()
    );
    assert_eq!(
        checker::part_quantity(base, Q::ZERO, false, Some(&fixed), 5.into()),
        base
    );
    let spread = Range::normal((-10).into(), 20.into());
    for (actual, expected) in [(3, 4), (4, 4), (5, 5), (6, 5)] {
        assert_eq!(
            checker::part_quantity(base, Q::ZERO, true, Some(&spread), actual.into()),
            expected.into()
        );
    }
}

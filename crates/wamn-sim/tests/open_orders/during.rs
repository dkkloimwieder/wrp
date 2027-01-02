//! Replan from the moment just before the next operation takes its parts.
use super::*;
use sim_core::{
    engine::{Loss, RandomEvents},
    ids::SupplyKey,
    random::Trial,
    settings::{Events, ReleasedWorkDates},
};

struct Capture {
    after: usize,
    now: SchedTime,
    states: BTreeMap<JobId, (SchedTime, World)>,
    reduced: Vec<SupplyKey>,
    log: Receipts,
}
impl Observer for Capture {
    fn reduced(&mut self, order: SupplyKey) {
        self.reduced.push(order);
    }
    fn advance(&mut self, now: SchedTime) -> Result<(), SimError> {
        self.now = now;
        Ok(())
    }
    fn take_parts(
        &mut self,
        world: &mut World,
        id: JobId,
        operation: usize,
        scope: sched_core::material::MaterialScope,
    ) -> Result<Vec<usize>, SimError> {
        if operation == self.after + 1 {
            self.states.insert(id, (self.now, world.clone()));
        }
        self.log.take_parts(world, id, operation, scope)
    }
    fn finish_job(
        &mut self,
        world: &mut World,
        id: JobId,
        good: Decimal,
        at: SchedTime,
    ) -> Result<Job, SimError> {
        if self.after + 1 == world.jobs()[&id].operations.len() {
            self.states.insert(id, (self.now, world.clone()));
        }
        self.log.finish_job(world, id, good, at)
    }
}
fn factory_run(
    data: &sim_core::input::StartData,
    after: usize,
    id: JobId,
    units: Decimal,
) -> TestResult<Capture> {
    forced(data, after, id, &[(after, units)])
}
fn forced(
    data: &sim_core::input::StartData,
    after: usize,
    id: JobId,
    losses: &[(usize, Decimal)],
) -> TestResult<Capture> {
    let case = &data.cases[0];
    let inputs = data.inputs(case)?;
    let factory = data.factory_of(case);
    let policy = &data.settings.policies[0];
    let watch = Watch::default();
    let mut planner =
        PolicyPlanner::new(factory, &inputs, &case.horizons, Some(11), policy, &watch)?;
    let world = World::new(inputs.opening.clone())?;
    let job = &world.jobs()[&id];
    let events = RandomEvents::new(Trial { seed: 1, number: 1 }, &Events::default())?.with_losses(
        losses
            .iter()
            .map(|&(operation, units)| Loss {
                item: factory.names.items[&job.node.item_id].clone(),
                site: factory.names.sites[&job.node.site_location_id].clone(),
                job: job.count,
                operation,
                units,
            })
            .collect(),
    );
    let start = data.settings.start_date;
    let end = start + chrono::Duration::days(7);
    let trial = TrialPlan {
        scope: policy.material_scope,
        release: &ReleaseRule::new(policy, &inputs.snapshot),
        replan_dates: &[start],
        schedule_dates: &[],
        counted_from: start,
        end_date: end,
        last_date: end,
        events: Some(&events),
        short_production: policy.effective_short_production(),
    };
    let mut log = Capture {
        after,
        now: SchedTime(0),
        states: BTreeMap::new(),
        reduced: Vec::new(),
        log: Receipts::default(),
    };
    simulate(&factory.factory(), &trial, world, &mut planner, &mut log)?;
    assert!(watch.plan.take().is_some() && watch.schedule.take().is_some());
    Ok(log)
}
fn again(
    data: &sim_core::input::StartData,
    (now, mut world): (SchedTime, World),
) -> TestResult<(mrp_core::PlanningSnapshot, SchedulingSnapshot)> {
    let case = &data.cases[0];
    let inputs = data.inputs(case)?;
    let factory = data.factory_of(case);
    let policy = &data.settings.policies[0];
    let watch = Watch::default();
    let mut planner =
        PolicyPlanner::new(factory, &inputs, &case.horizons, Some(11), policy, &watch)?;
    let today = factory.clock.date_at(now)?;
    let plan = planner.plan(today, now, &world)?;
    world.apply_plan(plan)?;
    planner.schedule(today, now, &world)?;
    Ok((
        watch.plan.take().ok_or("plan")?,
        watch.schedule.take().ok_or("schedule")?,
    ))
}
async fn setup(pool: &PgPool, whole: bool) -> TestResult<Factory> {
    let f = Factory::new(pool, "UTC").await?;
    sqlx::query("UPDATE unit_of_measure_type SET whole_units=$1")
        .bind(whole)
        .execute(pool)
        .await?;
    sqlx::raw_sql(
        "UPDATE item_source SET max_order_qty=NULL WHERE source_type='make';
        UPDATE sched_resource SET efficiency_factor=1;
        UPDATE bom_operation_line SET quantity_per_unit=1,component_yield_pct=100;
        UPDATE bom_operation SET setup_time=0,run_rate=3600",
    )
    .execute(pool)
    .await?;
    sqlx::query("UPDATE bom_operation_line SET quantity_per_unit=2 WHERE item_id=$1")
        .bind(f.bolt)
        .execute(pool)
        .await?;
    for (label, part) in [("shell", f.shell), ("bolt", f.bolt), ("motor", f.motor)] {
        f.west.stock(label, part, 1000).await?;
    }
    Ok(f)
}
async fn start(pool: &PgPool) -> TestResult<sim_core::input::StartData> {
    let mut settings = short();
    settings.policies[0].plan_capacity = Some(true);
    settings.policies[0].released_work_dates = Some(ReleasedWorkDates::Planned);
    Ok(start_data(pool, &prepare(pool, settings).await?).await?)
}
async fn hand(
    pool: PgPool,
    name: &str,
    order: i32,
    started: i32,
    yields: [i32; 2],
    loss: i32,
    want: [i32; 3],
) -> TestResult {
    let f = setup(&pool, true).await?;
    sqlx::query("UPDATE bom_operation SET operation_yield_pct=CASE WHEN id=$1 THEN $2::int WHEN id=$3 THEN $4::int ELSE 100 END").bind(f.pump_bom.operation).bind(yields[0]).bind(f.second_operation).bind(yields[1]).execute(&pool).await?;
    let sale = f.west.sales_order("first").await?;
    f.west.sales_line(sale, 1, f.pump, order, 0, 10).await?;
    converted(&pool, planned(&pool, f.pump, 1).await?[0], name).await?;
    let data = start(&pool).await?;
    let world = World::new(data.inputs(&data.cases[0])?.opening.clone())?;
    let (&id, job) = world.jobs().first_key_value().ok_or("job")?;
    assert_eq!(
        (job.quantity, job.start_qty),
        (order.into(), started.into())
    );
    let mut run = factory_run(&data, 0, id, loss.into())?;
    let (plan, schedule) = again(&data, run.states.remove(&id).ok_or("bench waiting")?)?;
    let done = &run.log.jobs[&id].1;
    assert_eq!(done.operations[0].scrapped, loss.into());
    let OperationStatus::Done(bench) = &done.operations[1].status else {
        return Err("bench".into());
    };
    let used = run.log.parts[&id][&f.bolt.to_string()];
    let count: Decimal = plan
        .supplies
        .iter()
        .filter(|s| s.id == id.key())
        .map(|s| s.remaining_qty)
        .sum();
    let bolt = f.bolt.to_string();
    let need: Decimal = plan.demands.iter().filter(|d| {
        let own=matches!(&d.enables_supply,Some(mrp_core::EnabledSupply::WorkOrder(k)) if k==&id.key());
        d.node.item_id.0==bolt && own
    }).map(|d|d.quantity).sum();
    let load = plan
        .capacity
        .as_ref()
        .ok_or("capacity")?
        .existing_orders
        .iter()
        .find(|o| o.id.0 == format!("work:{id}"))
        .ok_or("load")?
        .operations[0]
        .remaining_s;
    let scheduled = schedule
        .orders
        .iter()
        .find(|o| o.durable_key == id.work_key())
        .ok_or("schedule")?
        .operations[0]
        .remaining_qty;
    let got = [
        Decimal::from(load),
        scheduled,
        Decimal::from(bench.run_s),
        need,
        used,
        count,
    ];
    println!("{name} MRP schedule factory bolts used supply {got:?}");
    let [units, bolts, good] = want.map(Decimal::from);
    assert_eq!(got, [units, units, units, bolts, bolts, good]);
    Ok(())
}
#[sqlx::test(migrations = "../../migrations")]
async fn n(pool: PgPool) -> TestResult {
    hand(pool, "n", 8, 10, [100, 80], 1, [9, 18, 7]).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn o(pool: PgPool) -> TestResult {
    hand(pool, "o", 8, 10, [80, 100], 1, [9, 18, 8]).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn p(pool: PgPool) -> TestResult {
    hand(pool, "p", 8, 10, [90, 90], 0, [10, 20, 8]).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn q(pool: PgPool) -> TestResult {
    hand(pool, "q", 171, 200, [95, 90], 20, [180, 360, 162]).await
}

fn seconds(schedule: &SchedulingSnapshot, key: &str) -> TestResult<Vec<u64>> {
    schedule
        .orders
        .iter()
        .filter(|o| o.durable_key == key)
        .flat_map(|o| &o.operations)
        .map(|op| Ok(sched_core::run_s(key, op, Decimal::ONE)?))
        .collect()
}

async fn compare_losses(pool: PgPool, whole: bool) -> TestResult {
    let f = setup(&pool, whole).await?;
    let last:Uuid=sqlx::query_scalar("INSERT INTO bom_operation (bom_revision_id,line_number,number,work_center_id,type_id,status_id,run_rate,setup_time)
        SELECT bom_revision_id,30,'last',work_center_id,type_id,status_id,3600,0 FROM bom_operation WHERE id=$1 RETURNING id")
        .bind(f.pump_bom.operation).fetch_one(&pool).await?;
    sqlx::query("UPDATE bom_operation_line SET bom_operation_id=$1 WHERE item_id=$2 AND bom_operation_id=$3")
        .bind(last).bind(f.motor).bind(f.second_operation).execute(&pool).await?;
    let sale = f.west.sales_order("first").await?;
    f.west.sales_line(sale, 1, f.pump, 40, 0, 10).await?;
    let id = converted(&pool, planned(&pool, f.pump, 1).await?[0], "sample").await?;
    let status: i32 = sqlx::query_scalar("SELECT status_id FROM work_order_operation LIMIT 1")
        .fetch_one(&pool)
        .await?;
    let mut rng = StdRng::seed_from_u64(6001 + u64::from(whole));
    let at = factory::mrp::snapshot_at();
    let policy = &short().policies[0];
    let options = wamn_sched::ExtractOptions {
        snapshot_at: at,
        horizon_end_at: at + chrono::Duration::days(40),
        capacity_mode: sched_core::CapacityMode::Finite,
        direction: sched_core::Direction::Forward,
        material_mode: sched_core::MaterialConstraintMode::Off,
        supply_links: Some(policy.supply_links),
        material_scope: policy.material_scope,
        max_days_early: 0,
        priority_policy: sched_core::PriorityPolicy::DueDate,
        fail_fast: true,
        mrp_run_id: None,
    };
    sqlx::query("WITH h AS (
        INSERT INTO production_execution(number,site_location_id,started_at,ended_at)
        SELECT number,site_location_id,$1::timestamptz-interval '1 hour',$1 FROM work_order
        RETURNING id,started_at,ended_at)
        INSERT INTO production_execution_operation(production_execution_id,line_number,number,work_order_operation_id,work_center_id,started_at,ended_at,completed_quantity,uom_id)
        SELECT h.id,o.line_number,o.number,o.id,o.work_center_id,h.started_at,h.ended_at,0,o.uom_id FROM h CROSS JOIN work_order_operation o")
        .bind(at).execute(&pool).await?;
    for k in 0..18 {
        sqlx::query("UPDATE production_execution_operation SET completed_quantity=0")
            .execute(&pool)
            .await?;
        let pos = (k / 3) % 3;
        let line = i32::try_from((pos + 1) * 10)?;
        let mut started = Decimal::from(rng.random_range(10..=22) * 5);
        if !whole {
            started += Decimal::new(rng.random_range(1..1000), 3);
        }
        let loss =
            started / Decimal::from(5) + Decimal::from([-1, 0, 1][k % 3] * rng.random_range(1..=6));
        sqlx::query("UPDATE work_order SET start_qty=$1,quantity=$1,scrapped_quantity=0")
            .bind(started)
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE work_order_operation SET quantity=$1,status_id=$2,scrapped_quantity=0,
            operation_yield_pct=CASE WHEN line_number=$3 THEN 80 WHEN line_number>$3 THEN $4::int ELSE 100 END")
            .bind(started).bind(status).bind(line).bind(rng.random_range(82..=98)).execute(&pool).await?;
        sqlx::query("UPDATE work_order_operation_line SET expected_quantity=CASE WHEN item_id=$2 THEN 2*$1::numeric ELSE $1 END,consumed_quantity=0")
            .bind(started).bind(f.bolt).execute(&pool).await?;
        let data = start(&pool).await?;
        let world = World::new(data.inputs(&data.cases[0])?.opening.clone())?;
        let num = *world.jobs().keys().next().ok_or("job")?;
        let mut run = factory_run(&data, pos, num, loss)?;
        let state = run.states.remove(&num).ok_or("missing posting")?;
        let job = state.1.jobs()[&num].clone();
        assert_eq!(job.operations[pos].scrapped, loss);
        let (plan, schedule) = again(&data, state)?;
        sqlx::query("UPDATE work_order SET quantity=start_qty-$1,scrapped_quantity=$1")
            .bind(loss)
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE work_order_operation SET status_id=(SELECT id FROM work_order_operation_status WHERE code='closed'),
            scrapped_quantity=CASE WHEN line_number=$1 THEN $2::numeric ELSE 0 END WHERE line_number<=$1")
            .bind(line).bind(loss).execute(&pool).await?;
        sqlx::query("UPDATE work_order_operation_line l SET consumed_quantity=expected_quantity FROM work_order_operation o WHERE o.id=l.work_order_operation_id AND o.line_number<=$1")
            .bind(line).execute(&pool).await?;
        sqlx::query(
            "UPDATE production_execution_operation SET completed_quantity=$1 WHERE line_number<=$2",
        )
        .bind(started)
        .bind(line)
        .execute(&pool)
        .await?;
        let progress = wamn_mrp::progress::Progress::read(&mut *pool.acquire().await?).await?;
        let db = &progress.jobs[&id].work;
        assert_eq!(job.facts.steps, progress.jobs[&id].facts.steps);
        assert_eq!(job.quantity, db.good);
        for (i, step) in db.steps.iter().enumerate() {
            let got = job.step(i);
            assert_eq!(
                (got.material_input, got.units, got.open, got.loss),
                (step.material_input, step.units, step.open, step.loss),
                "sample {k} step {i}"
            );
        }
        let snapshot = wamn_mrp::extract(&pool, &wamn_mrp::ExtractOptions::new(at))
            .await?
            .snapshot;
        let needs: BTreeMap<_, _> = job
            .lines
            .iter()
            .filter(|l| !l.taken)
            .map(|l| (l.node.item_id.0.clone(), l.needed))
            .collect();
        check_plan(&snapshot, &id.to_string(), db.good, &needs)?;
        check_plan(&plan, &num.key().0, db.good, &needs)?;
        let stored = wamn_sched::extract(&pool, &options).await?.snapshot;
        let expected = stored
            .orders
            .iter()
            .flat_map(|o| &o.operations)
            .map(|op| sched_core::run_s("stored", op, Decimal::ONE))
            .collect::<Result<Vec<_>, _>>()?;
        let actual = seconds(&schedule, &num.work_key())?;
        assert_eq!(actual, expected, "sample {k}");
        assert_eq!(actual.len(), 2 - pos);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn whole_losses(pool: PgPool) -> TestResult {
    compare_losses(pool, true).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn fractional_losses(pool: PgPool) -> TestResult {
    compare_losses(pool, false).await
}

async fn family(pool: &PgPool, done: bool) -> TestResult<(Factory, Uuid, Uuid)> {
    let f = setup(pool, true).await?;
    sqlx::query(
        "UPDATE bom_operation SET operation_yield_pct=CASE WHEN id=$1 THEN 80 ELSE 100 END",
    )
    .bind(f.second_operation)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE bom_operation_line SET item_id=$1 WHERE item_id=$2")
        .bind(f.pump)
        .bind(f.slow)
        .execute(pool)
        .await?;
    if done {
        sqlx::query("INSERT INTO bom_operation (bom_revision_id,line_number,number,work_center_id,type_id,status_id,run_rate,setup_time)
        SELECT bom_revision_id,1,'first',work_center_id,type_id,status_id,3600,0 FROM bom_operation WHERE id IN (SELECT bom_operation_id FROM bom_operation_line WHERE item_id=$1)").bind(f.pump).execute(pool).await?;
    }
    let sale = f.west.sales_order("parent").await?;
    f.west.sales_line(sale, 1, f.valve, 8, 0, 10).await?;
    let parent = converted(pool, planned(pool, f.valve, 1).await?[0], "parent").await?;
    if done {
        sqlx::query("UPDATE work_order_operation SET status_id=(SELECT id FROM work_order_operation_status WHERE code='closed') WHERE work_order_id=$1 AND line_number=1").bind(parent).execute(pool).await?;
    }
    let child = converted(pool, planned(pool, f.pump, 1).await?[0], "child").await?;
    Ok((f, child, parent))
}

async fn family_start(pool: &PgPool) -> TestResult<sim_core::input::StartData> {
    let mut settings = short();
    settings.policies[0].allow_short_production = Some(true);
    Ok(start_data(pool, &prepare(pool, settings).await?).await?)
}

fn pair(data: &sim_core::input::StartData, f: &Factory) -> TestResult<(JobId, JobId)> {
    let world = World::new(data.inputs(&data.cases[0])?.opening.clone())?;
    let find = |item: Uuid| {
        world
            .jobs()
            .iter()
            .find(|(_, job)| job.node.item_id.0 == item.to_string())
            .map(|(&id, _)| id)
            .ok_or("job")
    };
    Ok((find(f.pump)?, find(f.valve)?))
}

async fn check_family(
    pool: PgPool,
    done: bool,
    press: i32,
    bench: i32,
    want: [i32; 5],
) -> TestResult {
    let (f, _, _) = family(&pool, done).await?;
    let data = family_start(&pool).await?;
    let (child, parent) = pair(&data, &f)?;
    let run = forced(&data, 0, child, &[(0, press.into()), (1, bench.into())])?;
    let world = &run.states[&child].1;
    let job = &world.jobs()[&child];
    assert_eq!(
        (job.facts.promised, job.facts.started),
        (8.into(), 10.into())
    );
    let above = &world.jobs()[&parent];
    if done {
        assert!(above.facts.steps[0].finished);
    }
    let claimed: Decimal = world
        .assignments()
        .claims(SupplyKey::Job(child))
        .iter()
        .map(|c| c.quantity)
        .sum();
    let (made, last) = &run.log.jobs[&parent];
    let got = [
        above.units(),
        claimed,
        run.log.jobs[&child].0,
        *made,
        last.scrapped(),
    ];
    if want[3] == 8 {
        assert!(run.reduced.is_empty());
    } else {
        assert_eq!(run.reduced, [SupplyKey::Job(child), SupplyKey::Job(parent)]);
    }
    let forecast = Decimal::from(if press == 3 { 5 } else { 7 });
    assert_eq!(job.quantity, forecast);
    let (plan, _) = again(&data, run.states[&child].clone())?;
    let supply: Decimal = plan
        .supplies
        .iter()
        .filter(|s| s.id == child.key())
        .map(|s| s.remaining_qty)
        .sum();
    assert_eq!(supply, forecast);
    assert_eq!(got, want.map(Decimal::from));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn family_r(pool: PgPool) -> TestResult {
    check_family(pool, false, 1, 1, [8, 8, 8, 8, 0]).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn family_s(pool: PgPool) -> TestResult {
    check_family(pool, false, 1, 2, [8, 8, 7, 7, 0]).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn family_t(pool: PgPool) -> TestResult {
    check_family(pool, false, 3, 0, [7, 7, 7, 7, 0]).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn family_r_started(pool: PgPool) -> TestResult {
    check_family(pool, true, 1, 1, [8, 8, 8, 8, 0]).await
}

async fn compare_claims(pool: PgPool, whole: bool, sale_day: i32, trip_day: i32) -> TestResult {
    use sim_core::ids::NeedKey;
    use wamn_mrp::ops::{PostScrap, post_scrap};
    let (f, child, parent) = family(&pool, false).await?;
    sqlx::query("UPDATE unit_of_measure_type SET whole_units=$1")
        .bind(whole)
        .execute(&pool)
        .await?;
    let sale = f.west.sales_order("direct").await?;
    let direct = f.west.sales_line(sale, 1, f.pump, 2, 0, sale_day).await?;
    f.east.policy(f.pump, Policy::default()).await?;
    f.east.transfer(f.pump, f.west.site.id, 1).await?;
    let trip = f
        .east
        .transfer_order("send", f.west.site.id, trip_day, trip_day + 1)
        .await?;
    let send = f.east.transfer_line(trip, 1, f.pump, 2, 0, 0).await?;
    let part:Uuid=sqlx::query_scalar("SELECT l.id FROM work_order_operation_line l JOIN work_order_operation o ON o.id=l.work_order_operation_id WHERE l.item_id=$1 AND o.work_order_id=$2").bind(f.pump).bind(parent).fetch_one(&pool).await?;
    let press: Uuid = sqlx::query_scalar(
        "SELECT id FROM work_order_operation WHERE work_order_id=$1 AND line_number=10",
    )
    .bind(child)
    .fetch_one(&pool)
    .await?;
    // Start twenty and expect sixteen at the bench and twelve at delivery.
    sqlx::query("UPDATE work_order SET quantity=12,start_qty=20 WHERE id=$1")
        .bind(child)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE work_order_operation SET quantity=20,operation_yield_pct=CASE WHEN line_number=10 THEN 80 ELSE 75 END WHERE work_order_id=$1").bind(child).execute(&pool).await?;
    resize_inputs(&pool, child, 20.into(), whole, None).await?;
    let allocation = f.west.allocation("claims").await?;
    for (i, need, n) in [
        (1, Demand::WorkInput(part), 8),
        (2, Demand::Sales(direct, None), 2),
        (3, Demand::Transfer(send), 2),
    ] {
        f.west
            .lock(allocation, i, f.pump, Supply::Work(child), need, n)
            .await?;
    }
    let data = family_start(&pool).await?;
    let (id, above) = pair(&data, &f)?;
    let mut rng = StdRng::seed_from_u64(771 + u64::from(whole));
    for i in 0..24 {
        let delta = if whole {
            Decimal::from(rng.random_range(1..=3))
        } else {
            Decimal::new(rng.random_range(1..3000), 3)
        };
        let loss = match i % 4 {
            0 => Decimal::from(4) - delta,
            1 => Decimal::from(4),
            2 => Decimal::from(4) + delta,
            _ => Decimal::from(8) + delta,
        };
        let run = factory_run(&data, 0, id, loss)?;
        let world = &run.states[&id].1;
        assert_eq!(world.jobs()[&id].operations[0].scrapped, loss);
        let mut got = [Decimal::ZERO; 3];
        for claim in world.assignments().claims(SupplyKey::Job(id)) {
            let k = match claim.need {
                NeedKey::JobLine(job, _) if job == above => 0,
                NeedKey::Sale(..) => 1,
                NeedKey::Transfer(..) => 2,
                _ => return Err("unexpected claim".into()),
            };
            got[k] += claim.quantity;
        }
        sqlx::query("UPDATE work_order SET quantity=12,scrapped_quantity=0 WHERE id=$1")
            .bind(child)
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE work_order_operation SET scrapped_quantity=0 WHERE id=$1")
            .bind(press)
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE allocation_line SET quantity=CASE WHEN line_number=1 THEN 8 ELSE 2 END,status_id=(SELECT id FROM allocation_line_status WHERE code='active') WHERE allocation_id=$1").bind(allocation).execute(&pool).await?;
        let posted = post_scrap(
            &pool,
            PostScrap {
                work_order_id: child,
                operation_id: press,
                quantity: loss,
                uom_id: f.west.uom,
                scrapped_at: factory::mrp::snapshot_at(),
                consumptions: vec![],
            },
        )
        .await?;
        let kept:Vec<Decimal>=sqlx::query_scalar("SELECT CASE WHEN s.code='active' THEN l.quantity ELSE 0 END FROM allocation_line l JOIN allocation_line_status s ON s.id=l.status_id WHERE l.allocation_id=$1 ORDER BY l.line_number").bind(allocation).fetch_all(&pool).await?;
        assert_eq!(got.as_slice(), kept, "sample {i} loss {loss}");
        assert_eq!(world.jobs()[&id].order_quantity(), posted.quantity);
        // Each parent unit and transfer unit needs exactly one child.
        assert_eq!(world.jobs()[&above].units(), kept[0]);
        let sent: Decimal = world.ordered().values().map(|row| row.quantity).sum();
        assert_eq!(sent, kept[2]);
        assert_eq!(
            world
                .sales()
                .iter()
                .find(|s| s.order.line.0 == direct.to_string())
                .ok_or("sale")?
                .order
                .quantity,
            Decimal::TWO
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn whole_claims(pool: PgPool) -> TestResult {
    compare_claims(pool, true, 2, 3).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn fractional_claims(pool: PgPool) -> TestResult {
    compare_claims(pool, false, 2, 3).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn transfer_last_claims(pool: PgPool) -> TestResult {
    compare_claims(pool, true, 2, 14).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn sale_last_claims(pool: PgPool) -> TestResult {
    compare_claims(pool, false, 11, 3).await
}

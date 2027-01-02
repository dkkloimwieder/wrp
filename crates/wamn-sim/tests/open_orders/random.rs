//! Compare the same open orders at the database and factory boundaries.
use super::*;
use mrp_core::open_job::{Facts, Posting};
use rand::{RngExt, SeedableRng, rngs::StdRng};
use sched_core::{SchedTime, SchedulingSnapshot};
use sim_core::{
    engine::Planner,
    planner::{PlanWatch, PolicyPlanner, Stage},
    world::World,
};
use std::cell::RefCell;
use std::collections::BTreeMap;

#[derive(Default)]
struct Watch {
    plan: RefCell<Option<mrp_core::PlanningSnapshot>>,
    schedule: RefCell<Option<SchedulingSnapshot>>,
}
impl PlanWatch for &Watch {
    fn stage(&self, _: chrono::NaiveDate, stage: Stage<'_>) {
        match stage {
            Stage::Mrp(s) => *self.plan.borrow_mut() = Some(s.clone()),
            Stage::Schedule(s) => *self.schedule.borrow_mut() = Some(s.clone()),
            _ => {}
        }
    }
}

fn replan(
    data: &sim_core::input::StartData,
) -> TestResult<(World, mrp_core::PlanningSnapshot, SchedulingSnapshot)> {
    let case = &data.cases[0];
    let inputs = data.inputs(case)?;
    let watch = Watch::default();
    let mut planner = PolicyPlanner::new(
        &data.conditions[0].factory,
        &inputs,
        &case.horizons,
        data.settings.conditions[0].known_days(),
        &data.settings.policies[0],
        &watch,
    )?;
    let mut world = World::new(inputs.opening.clone())?;
    let today = data.settings.start_date;
    let plan = planner.plan(today, SchedTime(0), &world)?;
    world.apply_plan(plan)?;
    planner.schedule(today, SchedTime(0), &world)?;
    Ok((
        world,
        watch.plan.take().ok_or("no replan")?,
        watch.schedule.take().ok_or("no schedule")?,
    ))
}

fn check_plan(
    plan: &mrp_core::PlanningSnapshot,
    id: &str,
    good: Decimal,
    needs: &BTreeMap<String, Decimal>,
) -> TestResult {
    let row = plan
        .supplies
        .iter()
        .find(|s| s.id.0 == id)
        .ok_or_else(|| format!("missing receipt {id}"))?;
    assert_eq!(row.remaining_qty, good, "job {id}");
    use mrp_core::EnabledSupply::{FirmPlannedOrder, WorkOrder};
    let parts: BTreeMap<_, _> = plan
        .demands
        .iter()
        .filter(
            |d| matches!(&d.enables_supply,Some(WorkOrder(key)|FirmPlannedOrder(key)) if key.0==id),
        )
        .map(|d| (d.node.item_id.0.clone(), d.quantity))
        .collect();
    assert_eq!(&parts, needs, "job {id}");
    Ok(())
}

use sim_core::{
    SimError,
    engine::{Observer, TrialPlan, simulate},
    ids::JobId,
    release::ReleaseRule,
};

#[derive(Default)]
struct Receipts {
    starts: BTreeMap<JobId, Job>,
    jobs: BTreeMap<JobId, (Decimal, Job)>,
    parts: BTreeMap<JobId, BTreeMap<String, Decimal>>,
}
impl Observer for Receipts {
    fn take_parts(
        &mut self,
        world: &mut World,
        id: JobId,
        operation: usize,
        scope: sched_core::material::MaterialScope,
    ) -> Result<Vec<usize>, SimError> {
        self.starts
            .entry(id)
            .or_insert_with(|| world.jobs()[&id].clone());
        let taken = world.take_parts(id, operation, scope, |node, qty| {
            *self
                .parts
                .entry(id)
                .or_default()
                .entry(node.item_id.0.clone())
                .or_default() += qty;
            Ok(Decimal::ZERO)
        })?;
        Ok(taken)
    }

    fn finish_job(
        &mut self,
        world: &mut World,
        id: JobId,
        good: Decimal,
        at: SchedTime,
    ) -> Result<Job, SimError> {
        let job = world.finish_job(id, good, at, Decimal::ZERO)?;
        self.jobs.insert(id, (good, job.clone()));
        Ok(job)
    }
}

fn finish(data: &sim_core::input::StartData) -> TestResult<Receipts> {
    finish_on(data, &[data.settings.start_date])
}
fn finish_on(
    data: &sim_core::input::StartData,
    dates: &[chrono::NaiveDate],
) -> TestResult<Receipts> {
    let case = &data.cases[0];
    let inputs = data.inputs(case)?;
    let factory = data.factory_of(case);
    let settings = &data.settings;
    let policy = &settings.policies[0];
    let watch = Watch::default();
    let mut planner = PolicyPlanner::new(
        factory,
        &inputs,
        &case.horizons,
        settings.conditions[0].known_days(),
        policy,
        &watch,
    )?;
    let trial = TrialPlan {
        scope: policy.material_scope,
        release: &ReleaseRule::new(policy, &inputs.snapshot),
        replan_dates: dates,
        schedule_dates: &[],
        counted_from: settings.counted_from().ok_or("start")?,
        end_date: settings.end_date().ok_or("end")?,
        last_date: settings.last_date().ok_or("last")?,
        events: None,
        short_production: policy.effective_short_production(),
    };
    let mut log = Receipts::default();
    simulate(
        &factory.factory(),
        &trial,
        World::new(inputs.opening.clone())?,
        &mut planner,
        &mut log,
    )?;
    Ok(log)
}

fn round(n: Decimal, whole: bool) -> Decimal {
    if whole {
        n.ceil()
    } else {
        n.round_dp_with_strategy(6, rust_decimal::RoundingStrategy::MidpointAwayFromZero)
    }
}

// Independent arithmetic for the small generated jobs. Never use an
// operation target to calculate the material or delivered quantity.
fn check_route(facts: &Facts, work: &mrp_core::open_job::Work) -> Decimal {
    let hundred = Decimal::ONE_HUNDRED;
    let mut basis = facts.started;
    let mut prefix = hundred;
    let mut input = basis;
    let mut losses = Vec::new();
    for (post, step) in facts.steps.iter().zip(&work.steps) {
        assert_eq!(step.material_input, input);
        if !post.finished {
            prefix = round(prefix * post.yield_pct / hundred, false);
        }
        let expected = basis * prefix / hundred;
        let left = input - post.scrap;
        let planned = input - expected;
        let outstanding = (input - post.completed.max(post.scrap)).max(Decimal::ZERO);
        let lost = planned.max(post.scrap).min(post.scrap + outstanding);
        if lost != planned {
            basis = input - lost;
            prefix = hundred;
        }
        input -= lost;
        losses.push(left - input);
        assert_eq!(step.output, input);
    }
    let receipt = if facts.whole {
        input.floor()
    } else {
        input.round_dp_with_strategy(6, rust_decimal::RoundingStrategy::AwayFromZero)
    };
    let commitment = receipt.min(facts.promised);
    assert_eq!(work.good, commitment - facts.built);
    let mut later = facts.steps.iter().map(|s| s.scrap).sum::<Decimal>();
    for ((step, post), loss) in work.steps.iter().zip(&facts.steps).zip(losses) {
        assert_eq!(step.loss, loss * (commitment - facts.built) / commitment);
        let built = ((step.material_input - later) * facts.built / commitment).trunc_with_scale(6);
        let target = post.target.unwrap_or(facts.started);
        let open = if post.finished {
            Decimal::ZERO
        } else {
            target - (facts.started - step.material_input) - (later + built).max(post.completed)
        };
        assert_eq!(step.open, open);
        later -= post.scrap;
    }
    receipt - facts.built
}

async fn compare(pool: PgPool, len: usize, whole: bool, plain: bool) -> TestResult {
    let mut rng = StdRng::seed_from_u64(1937 + u64::try_from(len)? * 17 + u64::from(whole));
    let f = Factory::new(&pool, "UTC").await?;
    // Compare with nominal MRP seconds on both presses.
    sqlx::query("UPDATE sched_resource SET efficiency_factor=1")
        .execute(&pool)
        .await?;
    if len == 1 {
        sqlx::query("UPDATE bom_operation_line SET bom_operation_id=$1,line_number=line_number+2 WHERE bom_operation_id=$2").bind(f.pump_bom.operation).bind(f.second_operation).execute(&pool).await?;
        sqlx::query("UPDATE bom_operation SET status_id=(SELECT id FROM bom_operation_status WHERE code='inactive') WHERE id=$1").bind(f.second_operation).execute(&pool).await?;
    }
    for i in 3..=len {
        sqlx::query("INSERT INTO bom_operation (bom_revision_id,line_number,number,work_center_id,type_id,status_id,run_rate,setup_time)
     SELECT bom_revision_id,$2,number || $2::int::text,work_center_id,type_id,status_id,run_rate,setup_time FROM bom_operation WHERE id=$1")
    .bind(f.pump_bom.operation).bind(i32::try_from(i*10)?).execute(&pool).await?;
    }
    sqlx::query("UPDATE bom_operation_line SET quantity_per_unit=1,component_yield_pct=CASE WHEN item_id=$1 AND NOT $2 THEN 80 ELSE 100 END").bind(f.kit).bind(plain).execute(&pool).await?;
    sqlx::query("UPDATE bom_operation SET run_rate=120,setup_time=0,operation_yield_pct=CASE WHEN id=$1 AND NOT $2 THEN 90 ELSE 100 END").bind(f.pump_bom.operation).bind(plain).execute(&pool).await?;
    sqlx::query("UPDATE unit_of_measure_type SET whole_units=$1")
        .bind(whole)
        .execute(&pool)
        .await?;
    let sale = f.west.sales_order("batch").await?;
    f.west.sales_line(sale, 1, f.pump, 210, 0, 10).await?;
    let mut orders = planned(&pool, f.pump, 30).await?;
    let firm = wamn_mrp::firm_planned_order(&pool, orders.pop().ok_or("no order")?).await?;
    let mut cases = BTreeMap::new();
    let mut variations = BTreeMap::new();
    let mut running = None;
    for (k, order) in orders.into_iter().enumerate() {
        let id = converted(&pool, order, &format!("job{k}")).await?;
        let started = Decimal::from(rng.random_range(75..=120))
            + if whole {
                Decimal::ZERO
            } else {
                Decimal::new(rng.random_range(0..1000000), 6)
            };
        let built = Decimal::from(rng.random_range(0..=6));
        let surplus = k == 1 && len > 1 && !plain;
        let limited = if len >= 3 && !plain && (2..8).contains(&k) {
            Some([0, len / 2, len - 1][(k - 2) / 2])
        } else {
            None
        };
        let (started, built) = if limited.is_some() {
            (started.floor(), Decimal::ZERO)
        } else if surplus {
            (Decimal::ONE_HUNDRED, Decimal::ZERO)
        } else {
            (started, built)
        };
        let closed = limited.unwrap_or_else(|| if surplus { 1 } else { rng.random_range(0..len) });
        let mut loss = Decimal::ZERO;
        let mut steps = vec![];
        for i in 0..len {
            let pct = if let Some(pos) = limited {
                if pos == i { 80.into() } else { 100.into() }
            } else if surplus && i == 0 {
                90.into()
            } else if plain || surplus {
                100.into()
            } else {
                [
                    100.into(),
                    90.into(),
                    95.into(),
                    Decimal::new(66_666667, 6),
                    Decimal::new(93_456789, 6),
                ][rng.random_range(0..5)]
            };
            let scrap = if let Some(pos) = limited {
                Decimal::from(u32::from(pos == i && k % 2 == 1))
            } else if surplus {
                Decimal::ZERO
            } else {
                Decimal::from(rng.random_range(0..=2))
            };
            loss += scrap;
            let finished = i < closed;
            let target = if k % 3 == 1 && !surplus && limited.is_none() {
                started - Decimal::TEN
            } else {
                started
            };
            let op:Uuid=sqlx::query_scalar("UPDATE work_order_operation SET quantity=$2,operation_yield_pct=$3,scrapped_quantity=$4,
          status_id=CASE WHEN $5 THEN (SELECT id FROM work_order_operation_status WHERE code='closed') ELSE status_id END
          WHERE work_order_id=$1 AND line_number=$6 RETURNING id")
          .bind(id).bind(target).bind(pct).bind(scrap).bind(finished).bind(i32::try_from(10*(i+1))?).fetch_one(&pool).await?;
            let completed = if limited == Some(i) {
                owner::progress(
                    &pool,
                    id,
                    i32::try_from(10 * (i + 1))?,
                    started - Decimal::ONE,
                )
                .await?;
                started - Decimal::ONE
            } else if k == 0 && i == closed {
                running = Some(op);
                sqlx::query("WITH e AS (INSERT INTO production_execution(number,site_location_id,started_at)
              SELECT 'exec',site_location_id,'2026-01-02' FROM work_order WHERE id=$1 RETURNING id,started_at)
              INSERT INTO production_execution_operation(production_execution_id,line_number,number,work_order_operation_id,work_center_id,started_at,completed_quantity,uom_id)
              SELECT e.id,1,'step',o.id,o.work_center_id,e.started_at,12,o.uom_id FROM e CROSS JOIN work_order_operation o WHERE o.id=$2").bind(id).bind(op).execute(&pool).await?;
                Decimal::from(12)
            } else {
                Decimal::ZERO
            };
            steps.push(Posting {
                yield_pct: pct,
                completed,
                scrap,
                finished,
                target: Some(target),
            });
        }
        let promised = started - loss - if surplus { Decimal::TEN } else { Decimal::ZERO };
        sqlx::query("UPDATE work_order SET start_qty=$2,quantity=$5,scrapped_quantity=$3,built_quantity=$4 WHERE id=$1").bind(id).bind(started).bind(loss).bind(built).bind(promised).execute(&pool).await?;
        resize_inputs(&pool, id, started, whole, (k % 5 == 0).then_some(f.shell)).await?;
        if k % 4 == 1 {
            sqlx::query("UPDATE work_order_operation_line l SET ratio_numerator=NULL,ratio_denominator=NULL,quantity_per_unit=0.3,expected_quantity=$2
            FROM work_order_operation o WHERE o.id=l.work_order_operation_id AND o.work_order_id=$1 AND l.item_id=$3").bind(id).bind(round(started*Decimal::new(3,1),whole)).bind(f.motor).execute(&pool).await?;
        }
        if k % 6 == 2 {
            sqlx::query("UPDATE work_order_operation_line l SET expected_quantity=0 FROM work_order_operation o WHERE o.id=l.work_order_operation_id AND o.work_order_id=$1 AND l.item_id=$2").bind(id).bind(f.motor).execute(&pool).await?;
        }
        variations.insert(id, k);
        cases.insert(
            id,
            Facts {
                started,
                promised,
                rate: Decimal::ONE,
                built,
                whole,
                steps,
            },
        );
    }
    sqlx::raw_sql("UPDATE bom_operation_line SET component_yield_pct=100; UPDATE bom_operation SET operation_yield_pct=100").execute(&pool).await?;
    for (label, item) in [("shell", f.shell), ("motor", f.motor), ("bolt", f.bolt)] {
        f.west.stock(label, item, 10000).await?;
    }
    if len >= 3 && !plain {
        for pos in [0, len / 2, len - 1] {
            for posted in [Decimal::ZERO, Decimal::ONE] {
                assert_eq!(
                    cases
                        .values()
                        .filter(|job| {
                            let s = &job.steps[pos];
                            s.scrap == posted
                                && !s.finished
                                && s.completed - s.scrap
                                    > job.started * s.yield_pct / Decimal::ONE_HUNDRED
                        })
                        .count(),
                    1
                );
            }
        }
    }
    let data = start_data(&pool, &prepare(&pool, short()).await?).await?;
    let (world, replanned, rescheduled) = replan(&data)?;
    let at = factory::mrp::snapshot_at();
    let log = finish(&data)?;
    let mut extract = wamn_mrp::ExtractOptions::new(at);
    extract.plan_capacity = Some(true);
    let run = wamn_mrp::run(
        &pool,
        &wamn_mrp::RunOptions {
            extract: extract.clone(),
            run_type: wamn_mrp::RunType::Authoritative,
            snapshot_uri: None,
        },
    )
    .await?
    .run_id;
    let db = wamn_mrp::extract(&pool, &extract).await?.snapshot;
    let policy = &data.settings.policies[0];
    let options = wamn_sched::ExtractOptions {
        snapshot_at: at,
        horizon_end_at: at + chrono::Duration::days(40),
        capacity_mode: sched_core::CapacityMode::Finite,
        direction: sched_core::Direction::Forward,
        material_mode: sched_core::MaterialConstraintMode::On,
        supply_links: Some(policy.supply_links),
        material_scope: policy.material_scope,
        max_days_early: policy.max_days_early,
        priority_policy: sched_core::PriorityPolicy::DueDate,
        fail_fast: true,
        mrp_run_id: Some(run),
    };
    let schedule = wamn_sched::extract(&pool, &options).await?.snapshot;
    // Stop the running execution without changing its progress. The new
    // schedule now includes its unfinished work too.
    sqlx::query("UPDATE production_execution_operation SET ended_at=started_at+interval '1 hour'")
        .execute(&pool)
        .await?;
    let schedule_id = wamn_sched::run(
        &pool,
        &wamn_sched::RunOptions {
            extract: options,
            run_type: wamn_sched::RunType::Simulation,
        },
    )
    .await?
    .run_id;
    let seconds=sqlx::query_as::<_,(Uuid,i32,i32)>("SELECT coalesce(j.work_order_id,j.firm_planned_order_id),o.line_number,o.run_s FROM sched_operation_schedule o JOIN sched_order j ON j.id=o.sched_order_id WHERE o.sched_run_id=$1 AND j.planned_order_id IS NULL").bind(schedule_id).fetch_all(&pool).await?;
    let capacity = db.capacity.as_ref().ok_or("no MRP capacity")?;
    let progress = wamn_mrp::progress::Progress::read(&mut *pool.acquire().await?).await?;
    use sqlx::Row as _;
    let mut material = Vec::<(Uuid, Uuid, Decimal)>::new();
    for line in progress
        .parts(
            &mut *pool.acquire().await?,
            "UTC",
            chrono::NaiveDate::default(),
        )
        .await?
    {
        if line.open {
            material.push((
                line.row.try_get("work_order_id")?,
                line.row.try_get("item_id")?,
                line.quantity.ok_or("invalid quantity")?,
            ));
        }
    }
    let mut opening = data.bases[0].opening.jobs.iter().collect::<Vec<_>>();
    opening.sort_by_key(|r| &r.0);
    assert_eq!(opening.len(), 30);
    for ((key, job), (num, after)) in opening.into_iter().zip(world.jobs()) {
        let id = Uuid::parse_str(key.split(':').next_back().ok_or("job key")?)?;
        let (good, needs, units, facts) = if id == firm.id {
            let mut needs = BTreeMap::new();
            let later = if len > 1 && !plain {
                firm.start_qty * Decimal::new(9, 1)
            } else {
                firm.start_qty
            };
            needs.insert(f.shell.to_string(), firm.start_qty);
            needs.insert(f.motor.to_string(), round(later, whole));
            needs.insert(
                f.bolt.to_string(),
                round(
                    if plain {
                        later
                    } else {
                        later / Decimal::new(8, 1)
                    },
                    whole,
                ),
            );
            let facts = Facts {
                started: firm.start_qty,
                promised: firm.quantity,
                built: Decimal::ZERO,
                whole,
                rate: Decimal::ONE,
                steps: (0..len)
                    .map(|i| Posting {
                        yield_pct: if i == 0 && !plain {
                            90.into()
                        } else {
                            100.into()
                        },
                        finished: false,
                        completed: Decimal::ZERO,
                        scrap: Decimal::ZERO,
                        target: None,
                    })
                    .collect(),
            };
            let work = facts.forecast()?;
            assert_eq!(work.good, firm.quantity);
            let units = work.steps.into_iter().map(|s| s.open).collect::<Vec<_>>();
            (firm.quantity, needs, units, facts)
        } else {
            let facts = &cases[&id];
            let work = facts.forecast()?;
            let stored = &progress.jobs[&id];
            assert_eq!(&stored.facts, facts);
            assert_eq!(stored.work, work);
            let mut needs = BTreeMap::new();
            for (item, position) in [
                (f.shell, 0),
                (f.motor, 1.min(len - 1)),
                (f.bolt, 1.min(len - 1)),
            ] {
                if facts.steps[position].finished {
                    continue;
                }
                let k = variations[&id];
                let manual = k % 5 == 0;
                let mut n = work.steps[position].material_input;
                if item == f.motor {
                    if k % 6 == 2 {
                        continue;
                    }
                    if k % 4 == 1 {
                        n *= Decimal::new(3, 1);
                    }
                }
                if item == f.shell && manual {
                    n += Decimal::TWO;
                }
                if item == f.bolt && !plain {
                    n /= Decimal::new(8, 1);
                }
                needs.insert(
                    item.to_string(),
                    if whole {
                        n.ceil()
                    } else {
                        n.round_dp_with_strategy(
                            6,
                            rust_decimal::RoundingStrategy::MidpointAwayFromZero,
                        )
                    },
                );
            }
            let actual: BTreeMap<_, _> = material
                .iter()
                .filter(|r| r.0 == id)
                .map(|r| (r.1.to_string(), r.2))
                .collect();
            assert_eq!(actual, needs);
            for (op, step) in stored.ids.iter().zip(&work.steps) {
                let row = schedule
                    .orders
                    .iter()
                    .flat_map(|r| &r.operations)
                    .find(|s| s.op_id.0 == op.to_string());
                let expected = if step.open.is_zero() || Some(*op) == running {
                    None
                } else {
                    Some(step.open)
                };
                assert_eq!(row.map(|s| s.remaining_qty), expected, "schedule {op}");
            }
            (
                work.good,
                needs,
                work.steps.iter().map(|s| s.open).collect(),
                facts.clone(),
            )
        };
        let (delivered, finished) = log
            .jobs
            .get(num)
            .ok_or_else(|| format!("unfinished {key}"))?;
        assert_eq!(
            log.parts.get(num).cloned().unwrap_or_default(),
            needs,
            "{key} consumed"
        );
        let work = facts.forecast()?;
        let mut duration = Vec::new();
        for (i, (op, step)) in finished.operations.iter().zip(&work.steps).enumerate() {
            assert_eq!(op.scrapped, step.loss, "{key} loss {i}");
            let OperationStatus::Done(row) = &op.status else {
                return Err("not done".into());
            };
            let expected = (step.open * Decimal::from(30)).ceil();
            assert_eq!(
                Decimal::from(row.standard_run_s),
                expected,
                "{key} factory {i}"
            );
            if step.open.is_zero() {
                continue;
            }
            duration.push(expected);
            let line = i32::try_from((i + 1) * 10)?;
            let actual = seconds
                .iter()
                .find(|s| s.0 == id && s.1 == line)
                .ok_or_else(|| format!("no schedule {key} {line}"))?;
            assert_eq!(Decimal::from(actual.2), expected, "{key} schedule {i}");
        }
        let load = capacity
            .existing_orders
            .iter()
            .find(|r| r.id.0.ends_with(&id.to_string()))
            .ok_or_else(|| format!("no load {key}"))?;
        assert_eq!(
            load.operations
                .iter()
                .map(|o| Decimal::from(o.remaining_s))
                .collect::<Vec<_>>(),
            duration,
            "{key} MRP"
        );
        assert_eq!(*delivered, check_route(&facts, &work), "{key} receipt");
        check_plan(&db, &id.to_string(), good, &needs)?;
        check_plan(&replanned, &num.key().0, good, &needs)?;
        for state in [job, after] {
            assert_eq!(state.quantity, good);
            let actual: BTreeMap<_, _> = state
                .lines
                .iter()
                .filter(|l| !l.taken)
                .map(|l| (l.node.item_id.0.clone(), l.needed))
                .collect();
            assert_eq!(actual, needs);
            for (i, _) in state.operations.iter().enumerate() {
                assert_eq!(state.step(i).open, units[i], "{key} step {i}");
            }
        }
        let order = rescheduled
            .orders
            .iter()
            .find(|r| r.durable_key == num.work_key())
            .ok_or("missing replan")?;
        assert_eq!(
            order
                .operations
                .iter()
                .map(|o| o.remaining_qty)
                .collect::<Vec<_>>(),
            units
                .into_iter()
                .filter(|n| !n.is_zero())
                .collect::<Vec<_>>()
        );
    }
    Ok(())
}
#[sqlx::test(migrations = "../../migrations")]
async fn route_1_true(pool: PgPool) -> TestResult {
    compare(pool, 1, true, false).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn route_1_false(pool: PgPool) -> TestResult {
    compare(pool, 1, false, false).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn route_2_true(pool: PgPool) -> TestResult {
    compare(pool, 2, true, false).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn route_2_false(pool: PgPool) -> TestResult {
    compare(pool, 2, false, false).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn route_3_true(pool: PgPool) -> TestResult {
    compare(pool, 3, true, false).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn route_3_false(pool: PgPool) -> TestResult {
    compare(pool, 3, false, false).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn route_4_true(pool: PgPool) -> TestResult {
    compare(pool, 4, true, false).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn route_4_false(pool: PgPool) -> TestResult {
    compare(pool, 4, false, false).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn route_5_true(pool: PgPool) -> TestResult {
    compare(pool, 5, true, false).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn route_5_false(pool: PgPool) -> TestResult {
    compare(pool, 5, false, false).await
}

#[test]
fn original_formulas_without_loss() -> TestResult {
    let mut rng = StdRng::seed_from_u64(4107);
    for _ in 0..300 {
        let len = rng.random_range(1..=5);
        let whole = rng.random_bool(0.5);
        let started = Decimal::from(rng.random_range(50..=200))
            + if whole {
                Decimal::ZERO
            } else {
                Decimal::new(rng.random_range(1..1000000), 6)
            };
        let closed = rng.random_range(0..len);
        let steps: Vec<_> = (0..len)
            .map(|i| Posting {
                yield_pct: 100.into(),
                scrap: Decimal::from(rng.random_range(0..=4)),
                finished: i < closed,
                completed: Decimal::from(rng.random_range(0..=20)),
                target: None,
            })
            .collect();
        let scrap = steps.iter().map(|o| o.scrap).sum::<Decimal>();
        let promised = started - scrap;
        let built = Decimal::from(rng.random_range(0..=12));
        let facts = Facts {
            started,
            promised,
            rate: Decimal::ONE,
            whole,
            built,
            steps,
        };
        let work = facts.forecast()?;
        assert_eq!(work.good, promised - built);
        let mut before = Decimal::ZERO;
        for (step, post) in work.steps.iter().zip(&facts.steps) {
            let from = scrap - before;
            let processed =
                (built * (started - before - from) / promised).trunc_with_scale(6) + from;
            let expected = if post.finished {
                Decimal::ZERO
            } else {
                (started - before - post.completed.max(processed)).max(Decimal::ZERO)
            };
            assert_eq!(step.open, expected);
            let part = mrp_core::open_job::Part {
                expected: started * Decimal::TWO,
                used: built,
                per_unit: None,
                line_rate: Decimal::ONE,
                ratio: Some((Decimal::TWO, Decimal::ONE)),
                pct: 100.into(),
                whole,
            };
            assert_eq!(
                part.balance(started, step.input),
                (started - before) * Decimal::TWO - built
            );
            before += post.scrap;
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn ordinary_routes(pool: PgPool) -> TestResult {
    compare(pool, 4, false, true).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn one_start_at_a_third(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    sqlx::raw_sql(
        "UPDATE bom_operation SET setup_time=0,run_rate=1,operation_yield_pct=100;
        UPDATE sched_resource SET efficiency_factor=1;
        UPDATE unit_of_measure_type SET whole_units=false;
        UPDATE bom_operation_line SET quantity_per_unit=1,component_yield_pct=100",
    )
    .execute(&pool)
    .await?;
    let sale = f.west.sales_order("one").await?;
    f.west.sales_line(sale, 1, f.pump, 1, 0, 10).await?;
    let id = converted(&pool, planned(&pool, f.pump, 1).await?[0], "one").await?;
    sqlx::query(
        "UPDATE work_order_operation SET operation_yield_pct=33.333333 WHERE line_number=10",
    )
    .execute(&pool)
    .await?;
    for (label, item) in [("shell", f.shell), ("motor", f.motor), ("bolt", f.bolt)] {
        f.west.stock(label, item, 10).await?;
    }
    let mut extract = wamn_mrp::ExtractOptions::new(factory::mrp::snapshot_at());
    extract.plan_capacity = Some(true);
    let db = wamn_mrp::extract(&pool, &extract).await?.snapshot;
    let capacity = db.capacity.ok_or("capacity")?;
    let order = capacity
        .existing_orders
        .iter()
        .find(|o| o.id.0.ends_with(&id.to_string()))
        .ok_or("order")?;
    assert_eq!(order.operations[0].remaining_s, 3600);
    assert_eq!(order.operations[1].remaining_s, 1200);
    let promise = Decimal::new(333334, 6);
    assert_eq!(
        db.supplies
            .iter()
            .find(|s| s.id.0 == id.to_string())
            .ok_or("receipt")?
            .remaining_qty,
        promise
    );
    assert_eq!(owner::schedule(&pool, id, extract).await?, [3600, 1200]);
    let data = start_data(&pool, &prepare(&pool, short()).await?).await?;
    let world = World::new(data.inputs(&data.cases[0])?.opening.clone())?;
    let job = world.jobs().keys().next().ok_or("job")?;
    let (_, first, _) = replan(&data)?;
    assert_eq!(
        first
            .supplies
            .iter()
            .find(|s| s.id.0 == job.key().0)
            .ok_or("factory supply")?
            .remaining_qty,
        promise
    );
    let log = finish(&data)?;
    let (good, job) = log.jobs.get(job).ok_or("unfinished")?;
    let OperationStatus::Done(press) = &job.operations[0].status else {
        return Err("no press".into());
    };
    assert_eq!(press.run_s, 3600);
    let OperationStatus::Done(bench) = &job.operations[1].status else {
        return Err("no bench".into());
    };
    assert_eq!(bench.run_s, 1200);
    assert_eq!(job.operations[1].scrapped, Decimal::ZERO);
    assert_eq!(*good, Decimal::new(333334, 6));
    Ok(())
}
mod during;
pub(super) mod owner;

#[sqlx::test(migrations = "../../migrations")]
async fn firm_order_keeps_removed_cover(pool: PgPool) -> TestResult {
    use factory::mrp::manufacturing::Bom;
    let f = Factory::new(&pool, "UTC").await?;
    let cover = f.slow;
    let washer = f.shell;
    let (id,revision,operation)=sqlx::query_as("SELECT r.bom_id,r.id,o.id FROM bom_operation_line l JOIN bom_operation o ON o.id=l.bom_operation_id JOIN bom_revision r ON r.id=o.bom_revision_id WHERE l.item_id=$1").bind(cover).fetch_one(&pool).await?;
    let bom = Bom {
        id,
        revision,
        operation,
    };
    f.west.component(bom, 2, f.bolt, 2, 100).await?;
    let items = [f.bolt, cover, washer];
    for (label, item) in ["bolts", "covers", "washers"].into_iter().zip(items) {
        f.west.stock(label, item, 100).await?;
    }
    let sale = f.west.sales_order("valves").await?;
    f.west.sales_line(sale, 1, f.valve, 10, 0, 9).await?;
    let first = planned(&pool, f.valve, 1).await?[0];
    wamn_mrp::firm_planned_order(&pool, first).await?;
    sqlx::query("DELETE FROM bom_operation_line WHERE item_id=$1")
        .bind(cover)
        .execute(&pool)
        .await?;
    f.west.component(bom, 3, washer, 1, 100).await?;
    f.west.sales_line(sale, 2, f.valve, 10, 0, 18).await?;
    let second = planned(&pool, f.valve, 1).await?[0];
    let run: Uuid = sqlx::query_scalar("SELECT mrp_run_id FROM mrp_planned_order WHERE id=$1")
        .bind(second)
        .fetch_one(&pool)
        .await?;
    let mut mrp = [[Decimal::ZERO; 3]; 2];
    let mut schedule = mrp;
    let mut needs = mrp;
    let mut used = mrp;
    let rows:Vec<(bool,Uuid,Decimal)>=sqlx::query_as("SELECT demand_firm_planned_order_line_id IS NULL,item_id,required_qty FROM mrp_requirement WHERE mrp_run_id=$1 AND item_id=ANY($2)").bind(run).bind(items.as_slice()).fetch_all(&pool).await?;
    for (new, item, n) in rows {
        mrp[usize::from(new)][items.iter().position(|i| *i == item).ok_or("part")?] += n;
    }
    let at = factory::mrp::snapshot_at();
    let policy = &short().policies[0];
    let options = wamn_sched::ExtractOptions {
        snapshot_at: at,
        horizon_end_at: at + chrono::Duration::days(40),
        capacity_mode: sched_core::CapacityMode::Finite,
        direction: sched_core::Direction::Forward,
        material_mode: sched_core::MaterialConstraintMode::On,
        supply_links: Some(sched_core::shared::SupplyLinks::Shared),
        material_scope: policy.material_scope,
        max_days_early: policy.max_days_early,
        priority_policy: sched_core::PriorityPolicy::DueDate,
        fail_fast: true,
        mrp_run_id: Some(run),
    };
    for p in wamn_sched::extract(&pool, &options).await?.snapshot.pools {
        if let Some(i) = items.iter().position(|id| id.to_string() == p.item_id.0) {
            for (node, n) in p.needs {
                if let sched_core::NodeKey::Operation(op) = node {
                    schedule[usize::from(matches!(
                        op.order_ref,
                        sched_core::OrderRef::PlannedOrder(_)
                    ))][i] += n;
                }
            }
        }
    }
    let data = start_data(&pool, &prepare(&pool, short()).await?).await?;
    let log = finish_on(
        &data,
        &data
            .settings
            .replan_dates(&data.settings.policies[0])
            .collect::<Vec<_>>(),
    )?;
    for (id, job) in &log.starts {
        if job.node.item_id.0 != f.valve.to_string() {
            continue;
        }
        let k = usize::try_from(job.count - 1)?;
        for (i, item) in items.iter().enumerate() {
            needs[k][i] = job
                .lines
                .iter()
                .filter(|l| l.node.item_id.0 == item.to_string())
                .map(|l| l.planned)
                .sum();
            used[k][i] = log.parts[id]
                .get(&item.to_string())
                .copied()
                .unwrap_or_default();
        }
    }
    let expected = [[20, 10, 0], [20, 0, 10]].map(|r| r.map(Decimal::from));
    assert_eq!([mrp, schedule, needs, used], [expected; 4]);
    Ok(())
}

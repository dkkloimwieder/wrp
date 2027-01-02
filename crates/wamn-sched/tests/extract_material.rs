mod common;

use chrono::{DateTime, Duration, Utc};
use common::mrp::allocation::{Demand, Supply};
use common::mrp::manufacturing::WorkOrder;
use common::mrp::planning::Policy;
use common::{Fixture, SchedFixture, at, snapshot_at};
use rust_decimal::Decimal;
use sched_core::{
    EdgeLag, ExceptionType, ExtKey, MaterialConstraintMode, MaterialStatus, NodeKey, OpKey,
    OrderRef, SchedTime, schedule,
};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_mrp::{convert_firm_planned_order, firm_planned_order};
use wamn_sched::{ExtractOptions, Extracted, RunOptions, RunType, extract, run};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn linked_op(node: &NodeKey) -> &OpKey {
    node.as_operation()
        .unwrap_or_else(|| unreachable!("the edge joins two operations"))
}

struct Job {
    f: Fixture,
    run: Uuid,
    part: Uuid,
    op: Uuid,
    work: Uuid,
    input: Uuid,
}

impl Job {
    async fn new(pool: &PgPool) -> sqlx::Result<Self> {
        let f = Fixture::new(pool.clone()).await?;
        let s = SchedFixture { base: &f };
        let cal = s.calendar("shift").await?;
        s.exception(cal, at(-1), at(4), true).await?;
        s.resource("machine", cal, "work_center", Some(f.site.work_center))
            .await?;
        let wo = f
            .work_order("assembly", f.item("assembly").await?, 1, 0, 2, 3)
            .await?;
        let part = f.item("part").await?;
        let input = f.work_order_input(wo, 1, part, 2, 0, 100).await?;
        sqlx::query("UPDATE work_order_operation SET run_rate = 1")
            .execute(pool)
            .await?;
        let run = sqlx::query_scalar(
            "INSERT INTO mrp_run (id, admission_seq, base_firming_seq, status, engine_version,
                 snapshot_at, calc_horizon_date)
             VALUES (uuidv7(), 1, 0, 'running', 'test', $1, '2026-02-01') RETURNING id",
        )
        .bind(at(0))
        .fetch_one(pool)
        .await?;
        Ok(Self {
            f,
            run,
            part,
            op: wo.operation,
            work: wo.id,
            input,
        })
    }

    fn options(&self) -> ExtractOptions {
        ExtractOptions {
            mrp_run_id: Some(self.run),
            supply_links: Some(sched_core::shared::SupplyLinks::Fixed),
            material_mode: MaterialConstraintMode::On,
            ..SchedFixture { base: &self.f }.options()
        }
    }

    async fn read(&self) -> Result<Extracted, wamn_sched::Error> {
        extract(&self.f.pool, &self.options()).await
    }

    async fn purchase_line(&self) -> sqlx::Result<Uuid> {
        let order = self.f.purchase_order(&Uuid::now_v7().to_string()).await?;
        self.f.purchase_line(order, 1, self.part, 1, 0, 1).await
    }

    async fn supply(&self, source: &'static str, id: Uuid) -> sqlx::Result<Uuid> {
        let column = match source {
            "transfer_in_transit" | "transfer_awaiting_dispatch" => "transfer_order_line",
            _ => source,
        };
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "INSERT INTO mrp_supply (id, mrp_run_id, supply_type, {column}_id)
             VALUES (uuidv7(), $1, $2, $3)
             ON CONFLICT ON CONSTRAINT mrp_supply_identity DO UPDATE SET supply_type = EXCLUDED.supply_type
             RETURNING id"
        )))
        .bind(self.run)
        .bind(source)
        .bind(id)
        .fetch_one(&self.f.pool)
        .await
    }

    async fn requirement(&self, uncovered: i32) -> sqlx::Result<Uuid> {
        sqlx::query_scalar(
            "INSERT INTO mrp_requirement (id, mrp_run_id, item_id, site_location_id, demand_pool_id,
                 demand_work_order_operation_line_id, enables_supply_id, need_date,
                 required_qty, covered_on_time_qty, uncovered_qty)
             SELECT uuidv7(), $1, l.item_id, w.site_location_id, l.demand_pool_id,
                    l.id, $4, '2026-01-07',
                    2, 2 - $3::int, $3
             FROM work_order_operation_line l
             JOIN work_order_operation o ON o.id = l.work_order_operation_id
             JOIN work_order w ON w.id = o.work_order_id WHERE l.id = $2 ORDER BY l.id RETURNING id",
        )
        .bind(self.run)
        .bind(self.input)
        .bind(uncovered)
        .bind(self.supply("work_order", self.work).await?)
        .fetch_one(&self.f.pool)
        .await
    }

    async fn peg(
        &self,
        need: Uuid,
        supply_type: &'static str,
        id: Option<Uuid>,
        day: Option<i32>,
        uncertain: bool,
    ) -> sqlx::Result<()> {
        let supply = if let Some(id) = id {
            self.supply(supply_type, id).await?
        } else {
            assert_eq!(supply_type, "inventory");
            sqlx::query_scalar("INSERT INTO mrp_supply (id, mrp_run_id, supply_type, item_id, site_location_id, demand_pool_id)
                SELECT uuidv7(), mrp_run_id, 'inventory', item_id, site_location_id, demand_pool_id
                FROM mrp_requirement WHERE mrp_run_id = $1 AND id = $2 RETURNING id")
                .bind(self.run).bind(need).fetch_one(&self.f.pool).await?
        };
        sqlx::query(
            "INSERT INTO mrp_pegging (id, mrp_run_id, requirement_id, pegging_type,
                 supply_id, effective_avail_date, supply_uncertain, pegged_qty)
             VALUES (uuidv7(), $1, $2, 'soft', $3, $4, $5, 1)",
        )
        .bind(self.run)
        .bind(need)
        .bind(supply)
        .bind(day.map(|d| at(d).date_naive()))
        .bind(uncertain)
        .execute(&self.f.pool)
        .await?;
        Ok(())
    }

    async fn planned_order(&self) -> sqlx::Result<Uuid> {
        let bom = self.f.bom("route", self.part).await?;
        let source = self.f.make(self.part, bom, 1).await?;
        sqlx::query("UPDATE bom_operation SET run_rate = 2")
            .execute(&self.f.pool)
            .await?;
        sqlx::query_scalar(
            "INSERT INTO mrp_planned_order (id, mrp_run_id, item_id, site_location_id, demand_pool_id,
                 item_source_id, order_type, bom_id, bom_revision_id, quantity, start_qty, required_release_date,
                 release_date, receipt_date, available_date, trigger_type)
             VALUES (uuidv7(), $1, $2, $3, $4, $5, 'work', $6, $7, 2, 2, '2026-01-05',
                     '2026-01-05', '2026-01-09', '2026-01-13', 'mrp_shortage') RETURNING id",
        )
        .bind(self.run)
        .bind(self.part)
        .bind(self.f.site.id)
        .bind(self.f.demand_pool)
        .bind(source)
        .bind(bom.id)
        .bind(bom.revision)
        .fetch_one(&self.f.pool)
        .await
    }

    async fn planned_input(&self, planned_order: Uuid, raw: Uuid) -> sqlx::Result<Uuid> {
        sqlx::query_scalar(
            "INSERT INTO mrp_requirement (id, mrp_run_id, item_id, site_location_id, demand_pool_id,
                 demand_planned_order_id, enables_supply_id, need_date,
                 required_qty, covered_on_time_qty)
             SELECT uuidv7(), mrp_run_id, $2, site_location_id, demand_pool_id, id, $3, release_date, 1, 1
             FROM mrp_planned_order WHERE id = $1 ORDER BY id RETURNING id",
        )
        .bind(planned_order)
        .bind(raw)
        .bind(self.supply("planned_order", planned_order).await?)
        .fetch_one(&self.f.pool)
        .await
    }

    async fn saved_input(&self, order: Uuid, item: Uuid, step: i32) -> sqlx::Result<Uuid> {
        let need = self.planned_input(order, item).await?;
        // Two units of the job need one part together.
        sqlx::query(
            "WITH component AS (
                INSERT INTO bom_operation_line (bom_operation_id, line_number, number, item_id,
                    quantity_per_unit, uom_id, type_id, status_id)
                SELECT id, 1, number || '-1', $2, 0.5, $3,
                       (SELECT id FROM bom_operation_line_type WHERE code = 'input'),
                       (SELECT id FROM bom_operation_line_status WHERE code = 'active')
                FROM bom_operation WHERE line_number = $1 RETURNING *
             ), saved AS (
                INSERT INTO mrp_run_component (mrp_run_id,bom_revision_id,bom_operation_line_id,
                    consuming_operation_id,quantity_per_unit,conversion_rate,component_stock_rate,
                    component_yield_pct,variable_consumption)
                SELECT $5,o.bom_revision_id,c.id,o.id,c.quantity_per_unit,1,1,100,false
                FROM component c JOIN bom_operation o ON o.id=c.bom_operation_id
                RETURNING bom_operation_line_id
             )
             UPDATE mrp_requirement SET bom_operation_line_id=saved.bom_operation_line_id
             FROM saved WHERE mrp_run_id=$5 AND id=$4",
        )
        .bind(step)
        .bind(item)
        .bind(self.f.uom)
        .bind(need)
        .bind(self.run)
        .execute(&self.f.pool)
        .await?;
        Ok(need)
    }

    async fn publish_mrp(&self) -> sqlx::Result<()> {
        sqlx::query("UPDATE mrp_run SET status = 'published' WHERE id = $1")
            .bind(self.run)
            .execute(&self.f.pool)
            .await?;
        sqlx::query("UPDATE mrp_planning_control SET authoritative_run_id = $1")
            .bind(self.run)
            .execute(&self.f.pool)
            .await?;
        Ok(())
    }

    async fn firm(&self, planned_order: Uuid) -> Result<Uuid, wamn_mrp::Error> {
        self.publish_mrp().await?;
        Ok(firm_planned_order(&self.f.pool, planned_order).await?.id)
    }

    async fn publish_schedule(&self) -> Result<wamn_sched::RunOutcome, wamn_sched::Error> {
        run(
            &self.f.pool,
            &RunOptions {
                extract: self.options(),
                run_type: RunType::Authoritative,
            },
        )
        .await
    }

    async fn blocked_reason(&self) -> TestResult<String> {
        let outcome = self.publish_schedule().await?;
        Ok(sqlx::query_scalar(
            "SELECT m.reason FROM sched_operation_schedule s
             JOIN sched_exception_message m
               ON (m.sched_run_id, m.operation_schedule_id) = (s.sched_run_id, s.id)
             WHERE s.sched_run_id = $1 AND s.work_order_operation_id = $2
               AND s.status = 'unscheduled' AND s.status_reason = 'material_unavailable'
               AND m.exception_type = 'material_unavailable'",
        )
        .bind(outcome.run_id)
        .bind(self.op)
        .fetch_one(&self.f.pool)
        .await?)
    }
}

async fn run_mrp(pool: &PgPool) -> Result<wamn_mrp::RunOutcome, wamn_mrp::Error> {
    wamn_mrp::run(
        pool,
        &wamn_mrp::RunOptions {
            extract: wamn_mrp::ExtractOptions::new(snapshot_at()),
            run_type: wamn_mrp::RunType::Authoritative,
            snapshot_uri: None,
        },
    )
    .await
}

async fn assembly_order(f: &Fixture) -> sqlx::Result<WorkOrder> {
    let s = SchedFixture { base: f };
    let cal = s.calendar("shift").await?;
    s.exception(cal, at(0), at(4), true).await?;
    s.resource("machine", cal, "work_center", Some(f.site.work_center))
        .await?;
    let item = f.item("assembly").await?;
    f.make(item, f.bom("route", item).await?, 1).await?;
    f.work_order("assembly", item, 1, 0, 0, 1).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn issuing_the_rounded_gross_input_allows_the_operation_to_start(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let (job, build) = f.rounded_gross_build().await?;
    let s = SchedFixture { base: &f };
    let cal = s.calendar("shift").await?;
    s.exception(cal, at(0), at(4), true).await?;
    s.resource("machine", cal, "work_center", Some(f.site.work_center))
        .await?;
    wamn_mrp::ops::post_build(&pool, build).await?;
    let mrp = run_mrp(&pool).await?;
    assert_eq!(mrp.counts.requirements, 0);
    let data = extract(
        &pool,
        &ExtractOptions {
            mrp_run_id: Some(mrp.run_id),
            material_mode: MaterialConstraintMode::On,
            ..s.options()
        },
    )
    .await?;
    let op = &schedule(&data.snapshot)?.operations[0];
    assert_eq!(op.op_key.op_id.0, job.operation.to_string());
    assert_eq!(op.scheduled_start_at, Some(SchedTime(0)));
    assert!(data.warnings.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn converted_input_blocks_only_when_a_base_unit_balance_remains(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let job = assembly_order(&f).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1")
        .execute(&pool)
        .await?;
    let part = f.item("part").await?;
    f.buy(part, 1).await?;
    f.policy(
        part,
        Policy {
            requires_engineering_def: true,
            ..Policy::default()
        },
    )
    .await?;
    let mut cases = f.clone();
    cases.uom = f.case;
    let input = cases
        .work_order_input(
            job,
            1,
            part,
            Decimal::new(990_001, 6),
            Decimal::new(1_100_001, 6),
            90,
        )
        .await?;
    // A ninth of a millionth in line units rounds up at 5 and down at 4.
    for rate in [5, 12, 4] {
        sqlx::query("UPDATE unit_of_measure SET conversion_rate = $1 WHERE id = $2")
            .bind(Decimal::from(rate))
            .bind(f.case)
            .execute(&pool)
            .await?;
        let mrp = run_mrp(&pool).await?;
        let qty: Option<Decimal> = sqlx::query_scalar(
            "SELECT required_qty FROM mrp_requirement
             WHERE mrp_run_id = $1 AND demand_work_order_operation_line_id = $2",
        )
        .bind(mrp.run_id)
        .bind(input)
        .fetch_optional(&pool)
        .await?;
        let data = extract(
            &pool,
            &ExtractOptions {
                mrp_run_id: Some(mrp.run_id),
                supply_links: Some(sched_core::shared::SupplyLinks::Fixed),
                material_mode: MaterialConstraintMode::On,
                ..SchedFixture { base: &f }.options()
            },
        )
        .await?;
        let status = data.snapshot.orders[0].operations[0].material_status;
        if rate == 4 {
            assert_eq!(qty, None);
            assert_eq!(status, MaterialStatus::NotRequired);
        } else {
            assert_eq!(qty, Some(Decimal::new(1, 6)));
            assert_eq!(mrp.counts.peggings, 0);
            assert_eq!(status, MaterialStatus::UnknownBlocked);
        }
        assert!(data.warnings.is_empty());
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn itemless_labor_requires_no_material(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    sqlx::query(
        "UPDATE work_order_operation_line
         SET item_id = NULL, uom_id = NULL, expected_quantity = 1,
             requirement_id = (SELECT id FROM operation_requirement WHERE code = 'labor')
         WHERE id = $1",
    )
    .bind(job.input)
    .execute(&pool)
    .await?;
    let data = job.read().await?;
    assert_eq!(
        data.snapshot.orders[0].operations[0].material_status,
        MaterialStatus::NotRequired,
        "{:?}",
        data.warnings
    );
    assert!(data.warnings.is_empty());
    assert!(
        schedule(&data.snapshot)?.operations[0]
            .scheduled_start_at
            .is_some()
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn ratio_without_expected_quantity_ejects_the_order_and_names_the_input(
    pool: PgPool,
) -> TestResult {
    let job = Job::new(&pool).await?;
    let number: String = sqlx::query_scalar(
        "UPDATE work_order_operation_line SET expected_quantity = NULL, quantity_per_unit = 1
         WHERE id = $1 RETURNING number",
    )
    .bind(job.input)
    .fetch_one(&pool)
    .await?;
    let data = job.read().await?;
    assert!(data.snapshot.orders.is_empty());
    assert_eq!(data.ejected_orders.len(), 1);
    // A failed MRP run cannot supply a new plan to scheduling.
    let options = SchedFixture { base: &job.f }.options();
    let outcome = run(
        &pool,
        &RunOptions {
            extract: options.clone(),
            run_type: RunType::Authoritative,
        },
    )
    .await?;
    let reason: String = sqlx::query_scalar(
        "SELECT m.reason FROM sched_operation_schedule s
         JOIN sched_exception_message m
           ON (m.sched_run_id, m.operation_schedule_id) = (s.sched_run_id, s.id)
         WHERE s.sched_run_id = $1 AND s.work_order_operation_id = $2
           AND s.status = 'unscheduled' AND s.status_reason = 'invalid_data'
           AND m.exception_type = 'invalid_data'",
    )
    .bind(outcome.run_id)
    .bind(job.op)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        reason,
        format!(
            "work_order_operation_line.expected_quantity is missing. \
             A positive ratio requires an absolute quantity. \
             On input {number}, work_order_operation_line.quantity_per_unit is 1.000000."
        )
    );
    // A positive ratio still requires an absolute quantity on an itemless line.
    sqlx::query("UPDATE work_order_operation_line SET item_id = NULL WHERE id = $1")
        .bind(job.input)
        .execute(&pool)
        .await?;
    let err = extract(
        &pool,
        &ExtractOptions {
            fail_fast: true,
            ..options
        },
    )
    .await
    .err()
    .ok_or("fail-fast accepted a ratio without a quantity")?;
    assert!(err.to_string().contains(&reason), "{err}");
    Ok(())
}

async fn phantom_assembly(
    pool: &PgPool,
    with_bolts: bool,
) -> TestResult<(wamn_mrp::PersistSummary, ExtractOptions)> {
    let f = Fixture::new(pool.clone()).await?;
    let assembly = assembly_order(&f).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1")
        .execute(pool)
        .await?;
    let kit = f.item("kit").await?;
    f.policy(
        kit,
        Policy {
            phantom: true,
            ..Policy::default()
        },
    )
    .await?;
    let bom = f.bom("kit", kit).await?;
    f.make(kit, bom, 1).await?;
    f.work_order_input(assembly, 1, kit, 1, 0, 100).await?;
    if with_bolts {
        let bolt = f.item("bolt").await?;
        f.buy(bolt, 1).await?;
        f.component(bom, 1, bolt, 2, 100).await?;
        f.stock("bolts", bolt, 2).await?;
    }
    let mrp = run_mrp(pool).await?;
    let options = ExtractOptions {
        mrp_run_id: Some(mrp.run_id),
        material_mode: MaterialConstraintMode::On,
        ..SchedFixture { base: &f }.options()
    };
    Ok((mrp.counts, options))
}

#[sqlx::test(migrations = "../../migrations")]
async fn stocked_phantom_kit_allows_assembly_to_start(pool: PgPool) -> TestResult {
    let (counts, options) = phantom_assembly(&pool, true).await?;
    let data = extract(&pool, &options).await?;
    assert_eq!((counts.requirements, counts.peggings), (2, 1));
    assert_eq!(counts.planned_orders, 0);
    assert!(data.warnings.is_empty());
    assert_eq!(
        schedule(&data.snapshot)?.operations[0].scheduled_start_at,
        Some(SchedTime(0))
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn empty_phantom_kit_requires_no_material(pool: PgPool) -> TestResult {
    let (counts, options) = phantom_assembly(&pool, false).await?;
    let data = extract(&pool, &options).await?;
    assert_eq!((counts.requirements, counts.peggings), (1, 0));
    assert!(data.warnings.is_empty());
    assert_eq!(
        data.snapshot.orders[0].operations[0].material_status,
        MaterialStatus::NotRequired
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn overdue_reserved_work_order_precedes_assembly(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let assembly = assembly_order(&f).await?;
    let part = f.item("part").await?;
    f.buy(part, 1).await?;
    let input = f.work_order_input(assembly, 1, part, 2, 0, 100).await?;
    f.stock("stock", part, 1).await?;
    let supply = f.work_order("supply", part, 1, 0, -2, -1).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1")
        .execute(&pool)
        .await?;
    f.lock(
        f.allocation("reserved").await?,
        1,
        part,
        Supply::Work(supply.id),
        Demand::WorkInput(input),
        1,
    )
    .await?;
    let mrp = run_mrp(&pool).await?;
    sqlx::query(
        "SELECT r.id FROM mrp_requirement r
         JOIN mrp_pegging p ON p.mrp_run_id = r.mrp_run_id AND p.requirement_id = r.id
         JOIN mrp_supply s ON s.mrp_run_id = p.mrp_run_id AND s.id = p.supply_id
         WHERE r.mrp_run_id = $1 AND r.demand_work_order_operation_line_id = $2
           AND r.required_qty = 2 AND r.uncovered_qty = 0 AND p.pegged_qty = 1
         GROUP BY r.id
         HAVING bool_or(s.supply_type = 'inventory' AND NOT p.supply_uncertain)
            AND bool_or(p.pegging_type = 'hard' AND NOT p.supply_uncertain AND s.work_order_id = $3)",
    )
    .bind(mrp.run_id)
    .bind(input)
    .bind(supply.id)
    .fetch_one(&pool)
    .await?;

    let options = ExtractOptions {
        mrp_run_id: Some(mrp.run_id),
        material_mode: MaterialConstraintMode::On,
        ..SchedFixture { base: &f }.options()
    };
    let snap = extract(&pool, &options).await?.snapshot;
    assert_eq!(snap.precedence_edges.len(), 1);
    let edge = &snap.precedence_edges[0];
    assert_eq!(
        linked_op(&edge.predecessor).op_id.0,
        supply.operation.to_string()
    );
    assert_eq!(
        linked_op(&edge.successor).op_id.0,
        assembly.operation.to_string()
    );
    let result = schedule(&snap)?;
    let supplier = result
        .operations
        .iter()
        .find(|op| op.op_key == *linked_op(&edge.predecessor))
        .ok_or("missing supplier")?;
    let consumer = result
        .operations
        .iter()
        .find(|op| op.op_key == *linked_op(&edge.successor))
        .ok_or("missing assembly")?;
    assert_eq!(supplier.scheduled_end_at, Some(SchedTime(3600)));
    assert_eq!(consumer.scheduled_start_at, supplier.scheduled_end_at);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_supply_blocks_assembly(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    job.requirement(2).await?;
    assert_eq!(
        job.read().await?.snapshot.orders[0].operations[0].material_status,
        MaterialStatus::UnknownBlocked
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn uncertain_purchase_receipt_blocks_assembly(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    let need = job.requirement(1).await?;
    for (day, uncertain) in [(Some(1), false), (None, true)] {
        job.peg(
            need,
            "purchase_order_line",
            Some(job.purchase_line().await?),
            day,
            uncertain,
        )
        .await?;
    }
    assert_eq!(
        job.read().await?.snapshot.orders[0].operations[0].material_status,
        MaterialStatus::UnknownBlocked
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn ejected_supplier_blocks_assembly_with_stock(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    let supply = job.f.work_order("supply", job.part, 1, 0, 0, 1).await?;
    let need = job.requirement(0).await?;
    job.peg(need, "inventory", None, None, false).await?;
    job.peg(need, "work_order", Some(supply.id), Some(1), false)
        .await?;
    let data = job.read().await?;
    assert_eq!(data.ejected_orders.len(), 1);
    assert!(data.snapshot.precedence_edges.is_empty());
    assert_eq!(
        data.snapshot.orders[0].operations[0].material_status,
        MaterialStatus::UnknownBlocked
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn ejected_supply_blocks_assembly_only_with_material_on(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    let supply = job.f.work_order("supply", job.part, 2, 0, 0, 1).await?;
    sqlx::query("UPDATE work_order_operation SET setup_time = -1 WHERE id = $1")
        .bind(supply.operation)
        .execute(&pool)
        .await?;
    let good = job.f.work_order("good", job.part, 1, 0, 0, 4).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1 WHERE id = $1")
        .bind(good.operation)
        .execute(&pool)
        .await?;
    let need = job.requirement(0).await?;
    for day in [1, 2] {
        job.peg(need, "work_order", Some(supply.id), Some(day), false)
            .await?;
    }
    job.publish_mrp().await?;

    let mut opts = job.options();
    opts.material_mode = MaterialConstraintMode::Off;
    let snap = extract(&pool, &opts).await?.snapshot;
    let result = schedule(&snap)?;
    let assembly = result
        .operations
        .iter()
        .find(|op| op.op_key.op_id.0 == job.op.to_string())
        .ok_or("missing assembly")?;
    assert_eq!(assembly.scheduled_start_at, Some(SchedTime(0)));
    assert_eq!(
        job.blocked_reason().await?,
        "Required material has no known arrival. It waits for work:test-supply, which has invalid data."
    );
    let faults: Vec<String> = sqlx::query_scalar(
        "SELECT m.reason
         FROM sched_operation_schedule s
         JOIN sched_exception_message m ON (m.sched_run_id, m.operation_schedule_id) = (s.sched_run_id, s.id)
         WHERE s.work_order_operation_id = $1 AND s.status = 'unscheduled'
           AND s.status_reason = 'invalid_data' AND m.exception_type = 'invalid_data'",
    ).bind(supply.operation).fetch_all(&pool).await?;
    assert_eq!(faults.len(), 2);
    assert!(faults.iter().any(|reason| reason.contains("setup_time")));
    assert!(faults.iter().any(|reason| reason.contains("run_rate")));
    let bookings: Vec<(Uuid, DateTime<Utc>, i64)> = sqlx::query_as(
        "SELECT s.work_order_operation_id, b.segment_start_at, l.load_s
         FROM sched_resource_booking b
         JOIN sched_operation_schedule s ON (s.sched_run_id, s.id) = (b.sched_run_id, b.operation_schedule_id)
         JOIN sched_capacity_load l ON l.sched_run_id = b.sched_run_id AND l.resource_id = b.resource_id
         JOIN sched_run r ON r.id = b.sched_run_id WHERE r.status = 'published'",
    ).fetch_all(&pool).await?;
    assert_eq!(bookings, [(good.operation, at(0), 3600)]);

    let mut fail_fast = RunOptions {
        extract: job.options(),
        run_type: RunType::Authoritative,
    };
    fail_fast.extract.fail_fast = true;
    assert!(
        run(&pool, &fail_fast)
            .await
            .is_err_and(|e| e.is_invalid_duration())
    );
    sqlx::query(
        "SELECT id FROM sched_run r WHERE status = 'failed' AND fail_fast
           AND NOT EXISTS (SELECT FROM sched_order WHERE sched_run_id = r.id)
           AND NOT EXISTS (SELECT FROM sched_capacity_load WHERE sched_run_id = r.id)
           AND NOT EXISTS (SELECT FROM sched_exception_message WHERE sched_run_id = r.id)",
    )
    .fetch_one(&pool)
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn planned_peg_names_the_ejected_firm_order(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    let planned = job.planned_order().await?;
    let need = job.requirement(0).await?;
    job.peg(need, "planned_order", Some(planned), Some(2), false)
        .await?;
    job.firm(planned).await?;
    sqlx::query("UPDATE bom_operation SET run_rate = NULL")
        .execute(&pool)
        .await?;
    assert_eq!(
        job.blocked_reason().await?,
        "Required material has no known arrival. It waits for firm_planned_order:test-part/test-site/COMMON/2026-01-05/2026-01-09/2, which has invalid data."
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn ejected_supplies_include_uncertain_pegs_in_durable_key_order(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    let need = job.requirement(1).await?;
    for (name, uncertain) in [("Z", true), ("A", false)] {
        let supply = job.f.work_order(name, job.part, 1, 0, 0, 1).await?;
        job.peg(need, "work_order", Some(supply.id), Some(1), uncertain)
            .await?;
    }
    job.publish_mrp().await?;
    assert_eq!(
        job.blocked_reason().await?,
        "Required material has no known arrival. It waits for work:test-A and work:test-Z, which have invalid data."
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn completed_supply_keeps_the_mrp_date_until_reopened_with_bad_data(
    pool: PgPool,
) -> TestResult {
    let job = Job::new(&pool).await?;
    let supply = job.f.work_order("supply", job.part, 2, 2, 0, 1).await?;
    let need = job.requirement(0).await?;
    for _ in 0..2 {
        job.peg(need, "work_order", Some(supply.id), Some(2), false)
            .await?;
    }
    let snap = job.read().await?.snapshot;
    assert!(snap.precedence_edges.is_empty());
    assert_eq!(
        snap.orders[0].operations[0].material_status,
        MaterialStatus::ReadyAt(SchedTime(172_800))
    );

    sqlx::query("UPDATE work_order SET built_quantity = 0 WHERE id = $1")
        .bind(supply.id)
        .execute(&pool)
        .await?;
    let reopened = job.read().await?.snapshot;
    assert!(reopened.precedence_edges.is_empty());
    assert_eq!(
        reopened.orders[0].operations[0].material_status,
        MaterialStatus::UnknownBlocked
    );
    SchedFixture { base: &job.f }
        .execution(supply.operation, "started", at(0))
        .await?;
    assert_eq!(job.read().await?.snapshot, snap);
    Ok(())
}

// A closed order brings no more units. MRP must run again and find another supply.
#[sqlx::test(migrations = "../../migrations")]
async fn a_supply_order_that_closed_without_its_units_has_no_date(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    let supply = job.f.work_order("supply", job.part, 2, 0, 0, 1).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1")
        .execute(&pool)
        .await?;
    let need = job.requirement(0).await?;
    // Two pegs of one unit each.
    for _ in 0..2 {
        job.peg(need, "work_order", Some(supply.id), Some(2), false)
            .await?;
    }
    job.publish_mrp().await?;
    assert_eq!(job.read().await?.snapshot.precedence_edges.len(), 1);
    let loss = wamn_mrp::ops::PostScrap {
        work_order_id: supply.id,
        operation_id: supply.operation,
        quantity: 2.into(),
        uom_id: job.f.uom,
        scrapped_at: at(0),
        consumptions: vec![],
    };
    assert!(wamn_mrp::ops::post_scrap(&pool, loss).await?.closed);
    let status = async || {
        let snapshot = job.read().await?.snapshot;
        assert_eq!(snapshot.orders.len(), 1);
        Ok::<_, wamn_sched::Error>(snapshot.orders[0].operations[0].material_status)
    };
    assert_eq!(status().await?, MaterialStatus::UnknownBlocked);
    assert_eq!(
        job.blocked_reason().await?,
        "Required material has no known arrival."
    );
    // One of the two units is not enough. With both, the order is only finished.
    let ready = MaterialStatus::ReadyAt(SchedTime(172_800));
    for (built, expected) in [(1, MaterialStatus::UnknownBlocked), (2, ready)] {
        sqlx::query("UPDATE work_order SET built_quantity = $2 WHERE id = $1")
            .bind(supply.id)
            .bind(built)
            .execute(&pool)
            .await?;
        assert_eq!(status().await?, expected, "{built} built");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn ejected_assembly_ignores_its_peg_until_repaired(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    let supply = job.f.work_order("supply", job.part, 2, 0, 0, 1).await?;
    let need = job.requirement(0).await?;
    job.peg(need, "work_order", Some(supply.id), Some(1), false)
        .await?;
    job.publish_mrp().await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = NULL WHERE id = $1")
        .bind(job.op)
        .execute(&pool)
        .await?;
    let outcome = job.publish_schedule().await?;
    assert_eq!(outcome.counts.operations, 2);
    assert_eq!(outcome.counts.exceptions, 2);
    assert!(outcome.warnings.is_empty());

    sqlx::query("UPDATE work_order_operation SET run_rate = 1 WHERE id = $1")
        .bind(job.op)
        .execute(&pool)
        .await?;
    assert!(job.blocked_reason().await?.contains("work:test-supply"));
    Ok(())
}

const MATERIAL_WARNING: &str = "Material was not checked, because the run has no MRP run.";

#[sqlx::test(migrations = "../../migrations")]
async fn missing_mrp_run_warns_only_when_material_is_on(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let mrp = run_mrp(&pool).await?;
    for run_type in [RunType::Authoritative, RunType::Simulation] {
        let mut options = RunOptions {
            run_type,
            extract: SchedFixture { base: &f }.options(),
        };
        assert!(run(&pool, &options).await?.warnings.is_empty());

        options.extract.material_mode = MaterialConstraintMode::On;
        options.extract.mrp_run_id = Some(mrp.run_id);
        assert!(run(&pool, &options).await?.warnings.is_empty());

        options.extract.mrp_run_id = None;
        assert_eq!(run(&pool, &options).await?.warnings, [MATERIAL_WARNING]);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn no_run_ignores_inputs_and_an_unknown_open_balance_warns(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    let mut opts = job.options();
    opts.mrp_run_id = None;
    let data = extract(&pool, &opts).await?;
    assert_eq!(
        data.snapshot.orders[0].operations[0].material_status,
        MaterialStatus::NotRequired
    );
    assert!(data.snapshot.precedence_edges.is_empty());
    assert_eq!(data.warnings, [MATERIAL_WARNING]);
    let data = job.read().await?;
    assert_eq!(
        data.snapshot.orders[0].operations[0].material_status,
        MaterialStatus::UnknownBlocked
    );
    assert_eq!(data.warnings.len(), 1);
    assert!(data.warnings[0].contains("test-assembly-10-1"));
    sqlx::query("UPDATE work_order_operation_line SET consumed_quantity = 2")
        .execute(&pool)
        .await?;
    let data = job.read().await?;
    assert!(data.warnings.is_empty());
    assert_eq!(
        data.snapshot.orders[0].operations[0].material_status,
        MaterialStatus::NotRequired
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn latest_external_receipt_uses_the_local_cutoff(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    let need = job.requirement(0).await?;
    for day in [2, 1] {
        job.peg(
            need,
            "purchase_order_line",
            Some(job.purchase_line().await?),
            Some(day),
            false,
        )
        .await?;
    }
    sqlx::query("UPDATE system_setting SET timezone = 'America/Chicago'")
        .execute(&pool)
        .await?;
    SchedFixture { base: &job.f }
        .site_policy("08:30".parse()?)
        .await?;
    let data = job.read().await?;
    // Wednesday 08:30 CST is 62.5 hours after Monday 00:00 UTC.
    assert_eq!(
        data.snapshot.orders[0].operations[0].material_status,
        MaterialStatus::ReadyAt(SchedTime(225_000))
    );
    assert_eq!(
        schedule(&data.snapshot)?.operations[0].scheduled_start_at,
        Some(SchedTime(225_000))
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn uncovered_input_only_blocks_its_operation_until_started(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    sqlx::query(
        "INSERT INTO work_order_operation (work_order_id, line_number, number, work_center_id,
             run_rate, type_id, status_id)
         SELECT work_order_id, 5, 'prep', work_center_id, 1, type_id, status_id
         FROM work_order_operation WHERE id = $1 ORDER BY id",
    )
    .bind(job.op)
    .execute(&pool)
    .await?;
    let need = job.requirement(1).await?;
    job.peg(
        need,
        "purchase_order_line",
        Some(job.purchase_line().await?),
        Some(2),
        false,
    )
    .await?;
    let data = job.read().await?;
    let ops = &data.snapshot.orders[0].operations;
    assert_eq!(ops[0].material_status, MaterialStatus::NotRequired);
    assert_eq!(ops[1].material_status, MaterialStatus::UnknownBlocked);
    assert!(data.warnings.is_empty());

    job.publish_mrp().await?;
    let outcome = job.publish_schedule().await?;
    let statuses: Vec<String> = sqlx::query_scalar(
        "SELECT status FROM sched_operation_schedule WHERE sched_run_id = $1 ORDER BY line_number",
    )
    .bind(outcome.run_id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(statuses, ["scheduled", "unscheduled"]);

    SchedFixture { base: &job.f }
        .execution(job.op, "started", at(-1))
        .await?;
    let data = job.read().await?;
    assert_eq!(data.snapshot.orders[0].operations, ops[..1]);
    assert!(data.warnings.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn stock_adds_no_limit_but_uncertain_supply_blocks(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    let need = job.requirement(0).await?;
    job.peg(need, "inventory", None, None, false).await?;
    sqlx::query("UPDATE mrp_pegging SET pegged_qty = 2")
        .execute(&pool)
        .await?;
    assert_eq!(
        job.read().await?.snapshot.orders[0].operations[0].material_status,
        MaterialStatus::NotRequired
    );
    sqlx::raw_sql(
        "UPDATE mrp_pegging SET pegged_qty = 1;
         UPDATE mrp_requirement SET covered_on_time_qty = 1, uncovered_qty = 1;",
    )
    .execute(&pool)
    .await?;
    job.peg(
        need,
        "purchase_order_line",
        Some(job.purchase_line().await?),
        None,
        true,
    )
    .await?;
    assert_eq!(
        job.read().await?.snapshot.orders[0].operations[0].material_status,
        MaterialStatus::UnknownBlocked
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn two_pegs_become_one_edge_even_with_material_off(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    let supply = job.f.work_order("supply", job.part, 2, 0, 0, 1).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 2 WHERE id = $1")
        .bind(supply.operation)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE item_planning_policy SET gr_processing_days = 1 WHERE item_id = $1")
        .bind(job.part)
        .execute(&pool)
        .await?;
    SchedFixture { base: &job.f }
        .site_policy("06:00".parse()?)
        .await?;
    let need = job.requirement(1).await?;
    job.peg(need, "work_order", Some(supply.id), Some(3), false)
        .await?;
    job.peg(need, "work_order", Some(supply.id), None, true)
        .await?;
    for mode in [MaterialConstraintMode::On, MaterialConstraintMode::Off] {
        let mut opts = job.options();
        opts.material_mode = mode;
        let snap = extract(&pool, &opts).await?.snapshot;
        assert_eq!(snap.precedence_edges.len(), 1);
        let edge = &snap.precedence_edges[0];
        assert_eq!(
            linked_op(&edge.predecessor).op_id.0,
            supply.operation.to_string()
        );
        assert_eq!(linked_op(&edge.successor).op_id.0, job.op.to_string());
        assert_eq!(
            edge.lag,
            EdgeLag::WorkingDays {
                site_day_table_id: ExtKey(job.f.site.id.to_string()),
                days: 1
            }
        );
        assert!(
            snap.orders
                .iter()
                .all(|o| o.operations[0].material_status == MaterialStatus::NotRequired)
        );
        let result = schedule(&snap)?;
        let pred = result
            .operations
            .iter()
            .find(|o| o.op_key == *linked_op(&edge.predecessor))
            .ok_or("missing supply")?;
        let succ = result
            .operations
            .iter()
            .find(|o| o.op_key == *linked_op(&edge.successor))
            .ok_or("missing assembly")?;
        // Supply finishes Monday at 01:00. One working day gives Tuesday at 06:00.
        assert_eq!(pred.scheduled_end_at, Some(SchedTime(3600)));
        assert_eq!(succ.scheduled_start_at, Some(SchedTime(108_000)));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn edge_requires_an_active_site_calendar(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    let planned_order = job.planned_order().await?;
    job.peg(
        job.requirement(0).await?,
        "planned_order",
        Some(planned_order),
        None,
        false,
    )
    .await?;
    sqlx::query("UPDATE calendar SET active = false")
        .execute(&pool)
        .await?;
    let err = job.read().await.err().ok_or("accepted missing calendar")?;
    assert!(err.is_missing_calendar());
    assert!(err.to_string().contains("test-site"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn cancelled_claim_blocks_the_original_peg(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    let planned_order = job.planned_order().await?;
    let need = job.requirement(0).await?;
    job.peg(need, "inventory", None, None, false).await?;
    job.peg(need, "planned_order", Some(planned_order), Some(2), false)
        .await?;
    job.firm(planned_order).await?;
    sqlx::query("UPDATE mrp_firm_planned_order SET status = 'cancelled'")
        .execute(&pool)
        .await?;
    let data = job.read().await?;
    assert!(data.snapshot.precedence_edges.is_empty());
    assert_eq!(
        data.snapshot.orders[0].operations[0].material_status,
        MaterialStatus::UnknownBlocked
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn planned_order_follows_firming_and_conversion_on_both_sides(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    let planned_order = job.planned_order().await?;
    sqlx::query("UPDATE mrp_planned_order SET release_date = '2026-01-07' WHERE id = $1")
        .bind(planned_order)
        .execute(&pool)
        .await?;
    job.peg(
        job.requirement(0).await?,
        "planned_order",
        Some(planned_order),
        Some(8),
        false,
    )
    .await?;
    let need = job
        .saved_input(planned_order, job.f.item("raw").await?, 10)
        .await?;
    job.peg(
        need,
        "purchase_order_line",
        Some(job.purchase_line().await?),
        Some(1),
        false,
    )
    .await?;
    sqlx::query("UPDATE calendar SET workday_mask = 31")
        .execute(&pool)
        .await?;
    let planned = OrderRef::PlannedOrder(ExtKey(planned_order.to_string()));
    let data = job.read().await?;
    assert_eq!(data.snapshot.precedence_edges.len(), 1);
    assert_eq!(
        linked_op(&data.snapshot.precedence_edges[0].predecessor).order_ref,
        planned
    );
    let firm_planned_order = job.firm(planned_order).await?;
    let firmed = OrderRef::FirmPlannedOrder(ExtKey(firm_planned_order.to_string()));
    let data = job.read().await?;
    let edge = &data.snapshot.precedence_edges[0];
    assert_eq!(linked_op(&edge.predecessor).order_ref, firmed);
    // Friday receipt to Tuesday availability spans Monday and Tuesday.
    assert_eq!(
        edge.lag,
        EdgeLag::WorkingDays {
            site_day_table_id: ExtKey(job.f.site.id.to_string()),
            days: 2
        }
    );
    let wo = convert_firm_planned_order(&pool, firm_planned_order).await?;
    let converted = OrderRef::WorkOrder(ExtKey(wo.order_id.to_string()));
    let data = job.read().await?;
    assert_eq!(data.snapshot.orders.len(), 2);
    assert_eq!(
        linked_op(&data.snapshot.precedence_edges[0].predecessor).order_ref,
        converted
    );
    assert!(data.warnings.is_empty());
    let supply = data
        .snapshot
        .orders
        .iter()
        .find(|o| o.order_ref == converted)
        .ok_or("missing converted order")?;
    assert_eq!(
        supply.operations[0].prior_planned_start_at,
        Some(SchedTime(172_800))
    );
    assert_eq!(
        supply.operations[0].material_status,
        MaterialStatus::ReadyAt(SchedTime(86_400))
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn firm_planned_order_line_follows_its_bom_operation_into_the_work_order(
    pool: PgPool,
) -> TestResult {
    let mut job = Job::new(&pool).await?;
    let planned_order = job.planned_order().await?;
    let raw = job.f.item("raw").await?;
    let operation: Uuid = sqlx::query_scalar(
        "INSERT INTO bom_operation (bom_revision_id, line_number, number, work_center_id,
             run_rate, type_id, status_id)
         SELECT bom_revision_id, 20, 'finish', work_center_id, 2, type_id, status_id
         FROM bom_operation ORDER BY id RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    let line: Uuid = sqlx::query_scalar(
        "INSERT INTO bom_operation_line (bom_operation_id, line_number, number, item_id,
             quantity_per_unit, uom_id, type_id, status_id)
         VALUES ($1, 1, 'raw', $2, 1, $3, (SELECT id FROM bom_operation_line_type WHERE code = 'input'),
                 (SELECT id FROM bom_operation_line_status WHERE code = 'active')) RETURNING id",
    )
    .bind(operation)
    .bind(raw)
    .bind(job.f.uom)
    .fetch_one(&pool)
    .await?;
    let firm_planned_order = job.firm(planned_order).await?;
    // A later run sees the firmed line and pegs it directly.
    let component: Uuid = sqlx::query_scalar(
        "INSERT INTO mrp_firm_planned_order_line
             (id, firm_planned_order_id, line_number, line_type, item_id,
             site_location_id, demand_pool_id, bom_operation_line_id, consuming_operation_id,
             quantity, need_date)
         VALUES (uuidv7(), $1, 1, 'component', $2, $3, $4, $5, $6, 1, '2026-01-05') RETURNING id",
    )
    .bind(firm_planned_order)
    .bind(raw)
    .bind(job.f.site.id)
    .bind(job.f.demand_pool)
    .bind(line)
    .bind(operation)
    .fetch_one(&pool)
    .await?;
    job.run = sqlx::query_scalar(
        "INSERT INTO mrp_run (id, admission_seq, base_firming_seq, status, engine_version,
             snapshot_at, calc_horizon_date)
         VALUES (uuidv7(), 2, 1, 'running', 'test', $1, '2026-02-01') RETURNING id",
    )
    .bind(at(0))
    .fetch_one(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO mrp_requirement (id, mrp_run_id, item_id, site_location_id, demand_pool_id,
             demand_firm_planned_order_line_id, enables_supply_id, need_date,
             required_qty, uncovered_qty)
         SELECT uuidv7(), $1, item_id, site_location_id, demand_pool_id, id, $3, need_date, 1, 1
         FROM mrp_firm_planned_order_line WHERE id = $2 ORDER BY id",
    )
    .bind(job.run)
    .bind(component)
    .bind(job.supply("firm_planned_order", firm_planned_order).await?)
    .execute(&pool)
    .await?;
    job.peg(
        job.requirement(2).await?,
        "firm_planned_order",
        Some(firm_planned_order),
        None,
        true,
    )
    .await?;
    for converted in [false, true] {
        if converted {
            convert_firm_planned_order(&pool, firm_planned_order).await?;
        }
        let data = job.read().await?;
        assert!(data.warnings.is_empty());
        let supply = data
            .snapshot
            .orders
            .iter()
            .find(|o| o.item_id.0 == job.part.to_string())
            .ok_or("missing supply")?;
        assert_eq!(
            supply.operations[0].material_status,
            MaterialStatus::NotRequired
        );
        assert_eq!(
            supply.operations[1].material_status,
            MaterialStatus::UnknownBlocked
        );
        assert_eq!(data.snapshot.precedence_edges.len(), 1);
        assert_eq!(
            linked_op(&data.snapshot.precedence_edges[0].predecessor).op_id,
            supply.operations[1].op_id
        );
    }
    // Line numbers repeat across operations. The added input has no MRP demand.
    sqlx::query(
        "INSERT INTO work_order_operation_line (work_order_operation_id, line_number, number,
             item_id, demand_pool_id, uom_id, expected_quantity, type_id, status_id)
         SELECT first_op.id, l.line_number, 'extra', l.item_id, l.demand_pool_id, l.uom_id,
                l.expected_quantity, l.type_id, l.status_id
         FROM work_order_operation_line l
         JOIN work_order_operation o ON o.id = l.work_order_operation_id
         JOIN work_order_operation first_op ON first_op.work_order_id = o.work_order_id
         WHERE l.bom_operation_line_id = $1 AND first_op.line_number = 10 ORDER BY l.id",
    )
    .bind(line)
    .execute(&pool)
    .await?;
    let data = job.read().await?;
    assert_eq!(data.warnings.len(), 1);
    assert!(data.warnings[0].contains("extra"));
    Ok(())
}

async fn stocked_input(pool: &PgPool, reserved: i32) -> TestResult<(Fixture, Uuid, RunOptions)> {
    let f = Fixture::new(pool.clone()).await?;
    wamn_mrp::set_planning_timezone(pool, "America/Chicago").await?;
    let assembly = assembly_order(&f).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1")
        .execute(pool)
        .await?;
    let part = f.item("part").await?;
    f.buy(part, 1).await?;
    let input = f.work_order_input(assembly, 1, part, 2, 0, 100).await?;
    f.lot_stock("batch", part, 2, 6).await?;
    sqlx::query("UPDATE lot SET expiration_at = expiration_at + interval '12 hours'")
        .execute(pool)
        .await?;
    if reserved > 0 {
        let stock: String = sqlx::query_scalar("SELECT id FROM inventory")
            .fetch_one(pool)
            .await?;
        f.lock(
            f.allocation("reserved").await?,
            1,
            part,
            Supply::Inventory(&stock),
            Demand::WorkInput(input),
            reserved,
        )
        .await?;
    }
    let options = RunOptions {
        run_type: RunType::Authoritative,
        extract: ExtractOptions {
            mrp_run_id: Some(run_mrp(pool).await?.run_id),
            supply_links: Some(sched_core::shared::SupplyLinks::Fixed),
            material_mode: MaterialConstraintMode::On,
            horizon_end_at: at(9),
            ..SchedFixture { base: &f }.options()
        },
    };
    Ok((f, assembly.operation, options))
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_13_remaining_quantity_after_mrp(pool: PgPool) -> TestResult {
    let (_, _, options) = stocked_input(&pool, 1).await?;
    for qty in [3, 1] {
        sqlx::query("UPDATE work_order_operation_line SET expected_quantity = $1")
            .bind(qty)
            .execute(&pool)
            .await?;
        let outcome = run(&pool, &options).await?;
        let scheduled: bool = sqlx::query_scalar(
            "SELECT scheduled_start_at IS NOT NULL FROM sched_operation_schedule WHERE sched_run_id = $1",
        )
        .bind(outcome.run_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(scheduled, qty == 1);
        if qty == 3 {
            assert_eq!(outcome.warnings.len(), 1);
            let warning = &outcome.warnings[0];
            assert!(
                warning.contains("3 base units remaining")
                    && warning.contains("required 2.")
                    && warning.contains("MRP must run again")
                    && !warning.contains(".000000"),
                "{warning}"
            );
        } else {
            assert!(outcome.warnings.is_empty());
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_open_need_of_a_whole_item_equals_the_need_of_mrp(pool: PgPool) -> TestResult {
    let (_, _, mut options) = stocked_input(&pool, 0).await?;
    sqlx::raw_sql(
        "UPDATE unit_of_measure_type SET whole_units = true;
         UPDATE work_order_operation_line SET expected_quantity = 4, component_yield_pct = 98.039216;
         UPDATE inventory SET quantity = 5",
    )
    .execute(&pool)
    .await?;
    options.extract.mrp_run_id = Some(run_mrp(&pool).await?.run_id);
    let outcome = run(&pool, &options).await?;
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);

    // 6.12 units need 7. MRP saw 4.08, which needs 5.
    sqlx::query("UPDATE work_order_operation_line SET expected_quantity = 6")
        .execute(&pool)
        .await?;
    let outcome = run(&pool, &options).await?;
    let [warning] = &outcome.warnings[..] else {
        return Err(format!("expected one warning, got {:?}", outcome.warnings).into());
    };
    assert!(
        warning.contains("7 base units remaining") && warning.contains("required 5."),
        "{warning}"
    );
    Ok(())
}

// 3 units need one dozen. A share of a dozen has no exact decimal number.
#[sqlx::test(migrations = "../../migrations")]
async fn the_need_after_a_loss_equals_the_need_of_mrp(pool: PgPool) -> TestResult {
    let (f, step, mut options) = stocked_input(&pool, 0).await?;
    sqlx::query("UPDATE work_order_operation_line SET expected_quantity = 1, uom_id = $1")
        .bind(f.case)
        .execute(&pool)
        .await?;
    sqlx::raw_sql(
        "UPDATE unit_of_measure_type SET whole_units = true;
         UPDATE inventory SET quantity = 12;
         UPDATE work_order SET quantity = 3, start_qty = 3;
         UPDATE work_order_operation SET quantity = 3;
         INSERT INTO work_order_operation
             (work_order_id, line_number, number, work_center_id, run_rate, type_id, status_id)
         SELECT work_order_id, 5, 'prepare', work_center_id, 1, type_id, status_id
         FROM work_order_operation",
    )
    .execute(&pool)
    .await?;
    let (work_order_id, operation_id) = sqlx::query_as(
        "SELECT work_order_id, id FROM work_order_operation WHERE number = 'prepare'",
    )
    .fetch_one(&pool)
    .await?;
    let loss = wamn_mrp::ops::PostScrap {
        work_order_id,
        operation_id,
        quantity: 1.into(),
        uom_id: f.uom,
        scrapped_at: at(0),
        consumptions: vec![],
    };
    // The run before the loss still covers the smaller need.
    let before = run_mrp(&pool).await?.run_id;
    wamn_mrp::ops::post_scrap(&pool, loss.clone()).await?;
    options.extract.mrp_run_id = Some(before);
    let outcome = run(&pool, &options).await?;
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    options.extract.mrp_run_id = Some(run_mrp(&pool).await?.run_id);
    let outcome = run(&pool, &options).await?;
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    // Read the number itself. A run after a second loss has a smaller need.
    wamn_mrp::ops::post_scrap(&pool, loss).await?;
    options.extract.mrp_run_id = Some(run_mrp(&pool).await?.run_id);
    sqlx::raw_sql(
        "UPDATE work_order_operation SET scrapped_quantity = 1 WHERE number = 'prepare';
         UPDATE work_order SET scrapped_quantity = 1",
    )
    .execute(&pool)
    .await?;
    let outcome = run(&pool, &options).await?;
    let [warning] = &outcome.warnings[..] else {
        return Err(format!("expected one warning, got {:?}", outcome.warnings).into());
    };
    let line: String = sqlx::query_scalar(
        "SELECT number FROM work_order_operation_line WHERE work_order_operation_id = $1",
    )
    .bind(step)
    .fetch_one(&pool)
    .await?;
    assert!(
        warning.contains(&line)
            && warning.contains("8 base units remaining")
            && warning.contains("required 4."),
        "{warning}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_changed_item_is_missing(pool: PgPool) -> TestResult {
    let (f, _, options) = stocked_input(&pool, 0).await?;
    sqlx::query("UPDATE work_order_operation_line SET item_id = $1")
        .bind(f.item("replacement").await?)
        .execute(&pool)
        .await?;
    let data = extract(&pool, &options.extract).await?;
    assert_eq!(
        data.snapshot.orders[0].operations[0].material_status,
        MaterialStatus::UnknownBlocked
    );
    assert_eq!(data.warnings.len(), 1);
    assert!(data.warnings[0].contains("is missing from MRP run"));
    Ok(())
}

async fn check_lot(
    pool: &PgPool,
    run_id: Uuid,
    operation: Uuid,
    start: DateTime<Utc>,
    expired_item: Option<&str>,
) -> TestResult {
    let (order, step, actual, status): (Uuid, Uuid, DateTime<Utc>, String) = sqlx::query_as(
        "SELECT sched_order_id, id, scheduled_start_at, status FROM sched_operation_schedule
         WHERE sched_run_id = $1 AND coalesce(work_order_operation_id, bom_operation_id) = $2",
    )
    .bind(run_id)
    .bind(operation)
    .fetch_one(pool)
    .await?;
    assert_eq!(status, "scheduled");
    assert_eq!(actual, start);
    let messages = sqlx::query(
        "SELECT sched_order_id, operation_schedule_id, occur_at, reason
         FROM sched_exception_message WHERE sched_run_id = $1 AND exception_type = 'expired_lot'",
    )
    .bind(run_id)
    .fetch_all(pool)
    .await?;
    assert_eq!(messages.len(), usize::from(expired_item.is_some()));
    if let Some(item) = expired_item {
        use sqlx::Row;
        let message = &messages[0];
        assert_eq!(message.try_get::<Uuid, _>("sched_order_id")?, order);
        assert_eq!(message.try_get::<Uuid, _>("operation_schedule_id")?, step);
        assert_eq!(message.try_get::<DateTime<Utc>, _>("occur_at")?, start);
        let reason: &str = message.try_get("reason")?;
        assert!(
            reason.contains("batch")
                && reason.contains(item)
                && reason.contains(&at(5).date_naive().to_string()),
            "{reason}"
        );
    }
    Ok(())
}

async fn check_capacity_delay(pool: &PgPool, reserved: i32) -> TestResult {
    let (f, target, mut options) = stocked_input(pool, reserved).await?;
    // The Chicago shifts start at 18:00 on day 5 and 01:00 on day 6.
    // The lot expires at 06:00 on day 6.
    let first = at(6);
    let next = at(6) + Duration::hours(7);
    let calendar = sqlx::query_scalar(
        "UPDATE shift_calendar_exception SET start_at = $1, end_at = $2 RETURNING shift_calendar_id",
    )
    .bind(first)
    .bind(first + Duration::hours(1))
    .fetch_one(pool)
    .await?;
    SchedFixture { base: &f }
        .exception(calendar, next, at(9), true)
        .await?;
    let alone = run(pool, &options).await?;
    check_lot(pool, alone.run_id, target, first, None).await?;

    options.extract.snapshot_at = at(7);
    let late = run(pool, &options).await?;
    check_lot(pool, late.run_id, target, at(7), Some("test-part")).await?;
    options.extract.snapshot_at = snapshot_at();

    let other = f
        .work_order("urgent", f.item("other").await?, 1, 0, -1, 0)
        .await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1 WHERE id = $1")
        .bind(other.operation)
        .execute(pool)
        .await?;
    let busy = run(pool, &options).await?;
    let booking: (DateTime<Utc>, DateTime<Utc>) = sqlx::query_as(
        "SELECT b.segment_start_at, b.segment_end_at FROM sched_resource_booking b
         JOIN sched_operation_schedule s ON s.sched_run_id = b.sched_run_id AND s.id = b.operation_schedule_id
         WHERE b.sched_run_id = $1 AND s.work_order_operation_id = $2",
    )
    .bind(busy.run_id)
    .bind(other.operation)
    .fetch_one(pool)
    .await?;
    assert_eq!(booking, (first, first + Duration::hours(1)));
    check_lot(pool, busy.run_id, target, next, Some("test-part")).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_15_free_lot_expires_before_start(pool: PgPool) -> TestResult {
    check_capacity_delay(&pool, 0).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_16_reserved_lot_expires_before_start(pool: PgPool) -> TestResult {
    check_capacity_delay(&pool, 2).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_17_material_off_ignores_expiry(pool: PgPool) -> TestResult {
    let (_, target, mut options) = stocked_input(&pool, 1).await?;
    sqlx::query("UPDATE shift_calendar_exception SET start_at = $1, end_at = $2")
        .bind(at(7))
        .bind(at(9))
        .execute(&pool)
        .await?;
    let on = run(&pool, &options).await?;
    check_lot(&pool, on.run_id, target, at(7), Some("test-part")).await?;
    options.extract.material_mode = MaterialConstraintMode::Off;
    let off = run(&pool, &options).await?;
    check_lot(&pool, off.run_id, target, at(7), None).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_growth_blocks_an_empty_phantom(pool: PgPool) -> TestResult {
    let (_, mut options) = phantom_assembly(&pool, false).await?;
    options.supply_links = Some(sched_core::shared::SupplyLinks::Fixed);
    for quantity in [Decimal::new(5, 1), Decimal::ONE, Decimal::TWO] {
        sqlx::query("UPDATE work_order_operation_line SET expected_quantity = $1")
            .bind(quantity)
            .execute(&pool)
            .await?;
        let data = extract(&pool, &options).await?;
        let status = data.snapshot.orders[0].operations[0].material_status;
        if quantity == Decimal::TWO {
            assert_eq!(status, MaterialStatus::UnknownBlocked);
            assert_eq!(data.warnings.len(), 1);
            assert!(data.warnings[0].contains("2 base units remaining"));
            assert!(data.warnings[0].contains("required 1."));
        } else {
            assert_eq!(status, MaterialStatus::NotRequired);
            assert!(data.warnings.is_empty());
        }
    }
    Ok(())
}

async fn kit_schedule(pool: &PgPool, convert: bool) -> TestResult<(RunOptions, Uuid)> {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let calendar = s.calendar("shift").await?;
    s.exception(calendar, at(5), at(5) + Duration::hours(1), true)
        .await?;
    s.exception(calendar, at(6), at(7), true).await?;
    s.resource("machine", calendar, "work_center", Some(f.site.work_center))
        .await?;

    let assembly = f.item("assembly").await?;
    let route = f.bom("assembly", assembly).await?;
    f.make(assembly, route, 1).await?;
    sqlx::query(
        "INSERT INTO bom_operation (bom_revision_id, line_number, number, work_center_id, type_id, status_id)
         SELECT bom_revision_id, 5, 'prepare', work_center_id, type_id, status_id
         FROM bom_operation WHERE id = $1",
    )
    .bind(route.operation)
    .execute(pool)
    .await?;
    let kit = f.item("kit").await?;
    f.component(route, 1, kit, 2, 100).await?;
    let contents = f.bom("kit", kit).await?;
    f.make(kit, contents, 1).await?;
    let bolt = f.item("bolt").await?;
    f.buy(bolt, 1).await?;
    f.component(contents, 1, bolt, 2, 100).await?;
    f.lot_stock("batch", bolt, 4, 6).await?;
    f.sales_line(f.sales_order("sale").await?, 1, assembly, 1, 0, 6)
        .await?;

    // Freeze the kit before MRP expands it into bolts.
    let firm = if convert {
        let first = run_mrp(pool).await?;
        let planned = sqlx::query_scalar(
            "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND item_id = $2",
        )
        .bind(first.run_id)
        .bind(assembly)
        .fetch_one(pool)
        .await?;
        Some(firm_planned_order(pool, planned).await?.id)
    } else {
        None
    };
    f.policy(
        kit,
        Policy {
            phantom: true,
            ..Policy::default()
        },
    )
    .await?;
    let mrp = run_mrp(pool).await?;
    sqlx::query("UPDATE bom_operation SET run_rate = 1 WHERE bom_revision_id = $1")
        .bind(route.revision)
        .execute(pool)
        .await?;
    let operation = if let Some(firm) = firm {
        let order = convert_firm_planned_order(pool, firm).await?;
        sqlx::query_scalar(
            "SELECT id FROM work_order_operation WHERE work_order_id = $1 AND bom_operation_id = $2",
        )
        .bind(order.order_id)
        .bind(route.operation)
        .fetch_one(pool)
        .await?
    } else {
        route.operation
    };
    Ok((
        RunOptions {
            run_type: RunType::Authoritative,
            extract: ExtractOptions {
                mrp_run_id: Some(mrp.run_id),
                supply_links: Some(sched_core::shared::SupplyLinks::Fixed),
                material_mode: MaterialConstraintMode::On,
                horizon_end_at: at(8),
                ..s.options()
            },
        },
        operation,
    ))
}

#[sqlx::test(migrations = "../../migrations")]
async fn converted_kit_uses_the_bolts_from_the_later_mrp_run(pool: PgPool) -> TestResult {
    let (options, assembly) = kit_schedule(&pool, true).await?;
    let outcome = run(&pool, &options).await?;
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    check_lot(&pool, outcome.run_id, assembly, at(6), Some("test-bolt")).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn planned_phantom_lot_expires_at_assembly_after_preparation(pool: PgPool) -> TestResult {
    let (options, assembly) = kit_schedule(&pool, false).await?;
    let outcome = run(&pool, &options).await?;
    let preparation: DateTime<Utc> = sqlx::query_scalar(
        "SELECT scheduled_start_at FROM sched_operation_schedule WHERE sched_run_id = $1 AND line_number = 5",
    )
    .bind(outcome.run_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(preparation, at(5));
    check_lot(&pool, outcome.run_id, assembly, at(6), Some("test-bolt")).await
}

async fn early_schedule(f: &Fixture) -> TestResult<RunOptions> {
    let s = SchedFixture { base: f };
    let mrp = run_mrp(&f.pool).await?;
    let calendar = s.calendar("shift").await?;
    s.exception(calendar, at(0), at(8), true).await?;
    s.resource("machine", calendar, "work_center", Some(f.site.work_center))
        .await?;
    sqlx::query("UPDATE bom_operation SET run_rate = 1")
        .execute(&f.pool)
        .await?;
    Ok(RunOptions {
        run_type: RunType::Simulation,
        extract: ExtractOptions {
            mrp_run_id: Some(mrp.run_id),
            supply_links: Some(sched_core::shared::SupplyLinks::Fixed),
            material_mode: MaterialConstraintMode::On,
            max_days_early: -1,
            horizon_end_at: at(8),
            ..s.options()
        },
    })
}

#[sqlx::test(migrations = "../../migrations")]
async fn stocked_jobs_start_early_in_due_date_order(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let product = f.item("product").await?;
    let route = f.bom("assembly", product).await?;
    f.make(product, route, 1).await?;
    let part = f.item("part").await?;
    f.buy(part, 1).await?;
    f.component(route, 1, part, 1, 100).await?;
    f.stock("parts", part, 2).await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, product, 1, 0, 4).await?;
    f.sales_line(sale, 2, product, 1, 0, 5).await?;
    let mut options = early_schedule(&f).await?;
    let later =
        sqlx::query_scalar("SELECT id FROM mrp_planned_order ORDER BY receipt_date DESC LIMIT 1")
            .fetch_one(&pool)
            .await?;
    firm_planned_order(&pool, later).await?;

    for (days, first, second) in [
        (0, Some(at(3)), Some(at(4))),
        (2, Some(at(1)), Some(at(2))),
        (-1, None, None),
    ] {
        options.extract.max_days_early = days;
        let result = run(&pool, &options).await?;
        let starts: Vec<(Option<DateTime<Utc>>, DateTime<Utc>)> = sqlx::query_as(
            "SELECT o.earliest_start_at, op.scheduled_start_at
             FROM sched_order o JOIN sched_operation_schedule op
               ON op.sched_run_id = o.sched_run_id AND op.sched_order_id = o.id
             WHERE o.sched_run_id = $1 ORDER BY o.planned_order_id IS NULL",
        )
        .bind(result.run_id)
        .fetch_all(&pool)
        .await?;
        assert_eq!(
            starts,
            [
                (first, first.unwrap_or(at(0))),
                (second, second.unwrap_or(at(0) + Duration::hours(1))),
            ],
            "max_days_early = {days}"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn early_subassembly_waits_for_purchase_and_parent_waits_for_subassembly(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let product = f.item("product").await?;
    let assembly = f.bom("assembly", product).await?;
    f.make(product, assembly, 1).await?;
    let part = f.item("part").await?;
    let machining = f.bom("machine", part).await?;
    f.make(part, machining, 1).await?;
    f.component(assembly, 1, part, 1, 100).await?;
    let raw = f.item("raw").await?;
    f.buy(raw, 1).await?;
    f.component(machining, 1, raw, 1, 100).await?;
    f.purchase_line(f.purchase_order("purchase").await?, 1, raw, 1, 0, 2)
        .await?;
    f.sales_line(f.sales_order("sale").await?, 1, product, 1, 0, 6)
        .await?;
    let mut options = early_schedule(&f).await?;
    // With unlimited capacity only the material dependency can hold the parent.
    options.extract.capacity_mode = sched_core::CapacityMode::Infinite;
    for firm in [false, true] {
        if firm {
            let orders = sqlx::query_scalar(
                "SELECT id FROM mrp_planned_order WHERE order_type = 'work' ORDER BY id",
            )
            .fetch_all(&pool)
            .await?;
            for order in orders {
                firm_planned_order(&pool, order).await?;
            }
        }
        let result = run(&pool, &options).await?;
        let starts: Vec<(Uuid, DateTime<Utc>)> = sqlx::query_as(
            "SELECT bom_operation_id, scheduled_start_at FROM sched_operation_schedule
             WHERE sched_run_id = $1 ORDER BY scheduled_start_at",
        )
        .bind(result.run_id)
        .fetch_all(&pool)
        .await?;
        assert_eq!(
            starts,
            [
                (machining.operation, at(2)),
                (assembly.operation, at(2) + Duration::hours(1)),
            ],
            "firm = {firm}"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn planned_order_waits_for_a_purchase_date_even_at_the_default_limit(
    pool: PgPool,
) -> TestResult {
    let job = Job::new(&pool).await?;
    let planned = job.planned_order().await?;
    let raw = job.f.item("raw").await?;
    let need = job.planned_input(planned, raw).await?;
    let purchase = job
        .f
        .purchase_line(job.f.purchase_order("raw").await?, 1, raw, 1, 0, 2)
        .await?;
    // An inconsistent peg has no availability date but leaves the uncertainty flag clear.
    job.peg(need, "purchase_order_line", Some(purchase), None, false)
        .await?;
    let placement = async |days| -> TestResult<_> {
        let mut options = job.options();
        options.max_days_early = days;
        let data = extract(&pool, &options).await?;
        let result = schedule(&data.snapshot)?;
        let op = result
            .operations
            .iter()
            .find(|op| matches!(op.op_key.order_ref, OrderRef::PlannedOrder(_)))
            .ok_or("missing planned operation")?;
        Ok((op.scheduled_start_at, op.status_reason))
    };
    for days in [0, -1] {
        assert_eq!(
            placement(days).await?,
            (None, Some(ExceptionType::MaterialUnavailable))
        );
    }

    sqlx::query("UPDATE mrp_pegging SET effective_avail_date = $1 WHERE requirement_id = $2")
        .bind(at(2).date_naive())
        .bind(need)
        .execute(&pool)
        .await?;
    for days in [0, -1] {
        assert_eq!(placement(days).await?, (Some(SchedTime(172_800)), None));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn early_start_waits_for_both_dated_stock_and_transfer(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    let planned = job.planned_order().await?;
    let stock = job
        .planned_input(planned, job.f.item("stock").await?)
        .await?;
    job.peg(stock, "inventory", None, Some(1), false).await?;
    let part = job.f.item("imported").await?;
    let need = job.planned_input(planned, part).await?;
    let origin = job.f.site("origin", job.f.site.subsidiary, 127).await?;
    let transfer = job.f.transfer_order("transfer", origin.id, 0, 2).await?;
    let line = job.f.transfer_line(transfer, 1, part, 1, 1, 0).await?;
    job.peg(need, "transfer_in_transit", Some(line), Some(2), false)
        .await?;

    let mut options = job.options();
    options.max_days_early = -1;
    for (stock_day, start_day) in [(1, 2), (3, 3)] {
        sqlx::query("UPDATE mrp_pegging SET effective_avail_date = $1 WHERE requirement_id = $2")
            .bind(at(stock_day).date_naive())
            .bind(stock)
            .execute(&pool)
            .await?;
        let data = extract(&pool, &options).await?;
        let result = schedule(&data.snapshot)?;
        let op = result
            .operations
            .iter()
            .find(|op| matches!(op.op_key.order_ref, OrderRef::PlannedOrder(_)))
            .ok_or("missing planned operation")?;
        assert_eq!(op.scheduled_start_at, Some(SchedTime(start_day * 86400)));
    }
    Ok(())
}

#[path = "extract_material/scope.rs"]
mod scope;

#[sqlx::test(migrations = "../../migrations")]
async fn shared_reads_stock_added_after_mrp(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    job.f.buy(job.part, 1).await?;
    let mut options = job.options();
    options.supply_links = None;
    let before = extract(&pool, &options).await?;
    let result = schedule(&before.snapshot)?;
    assert!(result.exceptions.iter().any(|e| e.exception_type
        == ExceptionType::MaterialUnavailable
        && e.reason.contains("part")));
    job.f.stock("new", job.part, 2).await?;
    let after = extract(&pool, &options).await?;
    let result = schedule(&after.snapshot)?;
    sched_core::verify_schedule(&after.snapshot, &result)?;
    assert!(
        result
            .operations
            .iter()
            .all(|o| o.scheduled_start_at.is_some())
    );
    Ok(())
}

async fn shared_job(pool: &PgPool) -> TestResult<ExtractOptions> {
    let job = Job::new(pool).await?;
    job.f.buy(job.part, 1).await?;
    let mut options = job.options();
    options.supply_links = None;
    Ok(options)
}
#[sqlx::test(migrations = "../../migrations")]
async fn shared_fault(pool: PgPool) -> TestResult {
    let options = shared_job(&pool).await?;
    sqlx::query("UPDATE work_order_operation_line SET expected_quantity=NULL, quantity_per_unit=1")
        .execute(&pool)
        .await?;
    let data = extract(&pool, &options).await?;
    assert_eq!(data.ejected_orders.len(), 1);
    assert!(data.snapshot.pools.is_empty());
    Ok(())
}
#[sqlx::test(migrations = "../../migrations")]
async fn shared_undated(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    job.f.buy(job.part, 1).await?;
    let maker = job.f.work_order("maker", job.part, 2, 0, 1, 2).await?;
    sqlx::query(
        "UPDATE work_order SET planned_end_at=NULL, required_completion_at=NULL WHERE id=$1",
    )
    .bind(maker.id)
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE work_order_operation SET run_rate=1")
        .execute(&pool)
        .await?;
    let mut options = job.options();
    options.supply_links = None;
    let data = extract(&pool, &options).await?;
    assert!(data.snapshot.pools.iter().any(|p| !p.outputs.is_empty()));
    Ok(())
}
#[sqlx::test(migrations = "../../migrations")]
async fn shared_scope(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    job.f.buy(job.part, 1).await?;
    let run=sqlx::query_scalar("INSERT INTO mrp_run(id,subsidiary_id,simulation,admission_seq,base_firming_seq,status,engine_version,snapshot_at,calc_horizon_date) VALUES(uuidv7(),$1,true,0,0,'running','test',$2,'2026-02-01') RETURNING id").bind(job.f.subsidiary("other").await?).bind(at(0)).fetch_one(&pool).await?;
    let mut options = job.options();
    options.supply_links = None;
    options.mrp_run_id = Some(run);
    assert!(!extract(&pool, &options).await?.snapshot.pools.is_empty());
    Ok(())
}
#[sqlx::test(migrations = "../../migrations")]
async fn shared_future(pool: PgPool) -> TestResult {
    let options = shared_job(&pool).await?;
    sqlx::query("UPDATE work_order_operation SET planned_start_at='2030-01-01', planned_end_at='2030-01-02'").execute(&pool).await?;
    assert!(!extract(&pool, &options).await?.snapshot.pools.is_empty());
    Ok(())
}
#[sqlx::test(migrations = "../../migrations")]
async fn shared_kit(pool: PgPool) -> TestResult {
    let (mut options, assembly) = kit_schedule(&pool, false).await?;
    options.extract.supply_links = None;
    options.extract.material_scope = sched_core::material::MaterialScope::Operation;
    let data = extract(&pool, &options.extract).await?;
    assert!(
        data.snapshot
            .pools
            .iter()
            .flat_map(|p| &p.needs)
            .any(|(k, _)| k
                .as_operation()
                .is_some_and(|o| o.op_id.0 == assembly.to_string()))
    );
    Ok(())
}
#[sqlx::test(migrations = "../../migrations")]
async fn shared_reserved(pool: PgPool) -> TestResult {
    let (_, target, mut options) = stocked_input(&pool, 2).await?;
    options.extract.supply_links = None;
    sqlx::query("UPDATE shift_calendar_exception SET start_at=$1,end_at=$2")
        .bind(at(7))
        .bind(at(9))
        .execute(&pool)
        .await?;
    let on = run(&pool, &options).await?;
    check_lot(&pool, on.run_id, target, at(7), Some("test-part")).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn shared_future_reservation(pool: PgPool) -> TestResult {
    let j = Job::new(&pool).await?;
    let f = &j.f;
    f.buy(j.part, 1).await?;
    let stock = f.stock("bin", j.part, 2).await?;
    let line = f
        .sales_line(f.sales_order("sale").await?, 1, j.part, 2, 0, 300)
        .await?;
    f.lock(
        f.allocation("lock").await?,
        1,
        j.part,
        Supply::Inventory(&stock),
        Demand::Sales(line, None),
        2,
    )
    .await?;
    let mut options = j.options();
    options.supply_links = None;
    let data = extract(&pool, &options).await?;
    assert_eq!(
        schedule(&data.snapshot)?.operations[0].status_reason,
        Some(ExceptionType::MaterialUnavailable)
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn shared_ejected_reservation(pool: PgPool) -> TestResult {
    let j = Job::new(&pool).await?;
    let f = &j.f;
    f.buy(j.part, 1).await?;
    f.stock("bin", j.part, 2).await?;
    let maker = f.work_order("maker", j.part, 2, 0, 1, 2).await?;
    f.lock(
        f.allocation("lock").await?,
        1,
        j.part,
        Supply::Work(maker.id),
        Demand::WorkInput(j.input),
        2,
    )
    .await?;
    sqlx::query("UPDATE work_order SET required_completion_at='infinity' WHERE id=$1")
        .bind(maker.id)
        .execute(&pool)
        .await?;
    let mut options = j.options();
    options.supply_links = None;
    let data = extract(&pool, &options).await?;
    assert_eq!(data.ejected_orders.len(), 1);
    assert_eq!(
        schedule(&data.snapshot)?.operations[0].status_reason,
        Some(ExceptionType::MaterialUnavailable)
    );
    assert!(
        data.ejected_supplies
            .values()
            .flatten()
            .any(|n| n.contains("maker"))
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn shared_sale_reservation(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let shop = SchedFixture { base: &f };
    let cal = shop.calendar("full").await?;
    shop.exception(cal, at(0), at(20), true).await?;
    shop.resource("one", cal, "work_center", Some(f.site.work_center))
        .await?;
    let item = f.item("part").await?;
    f.buy(item, 1).await?;
    f.work_order("maker", item, 4, 0, 1, 2).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate=1")
        .execute(&pool)
        .await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, item, 8, 0, 3)
        .await?;
    let buy = f
        .purchase_line(f.purchase_order("buy").await?, 1, item, 4, 0, 8)
        .await?;
    f.lock(
        f.allocation("lock").await?,
        1,
        item,
        Supply::Purchase(buy, None),
        Demand::Sales(sale, None),
        4,
    )
    .await?;
    let mrp = run_mrp(&pool).await?;
    let extract = ExtractOptions {
        mrp_run_id: Some(mrp.run_id),
        material_mode: MaterialConstraintMode::On,
        horizon_end_at: at(20),
        ..shop.options()
    };
    let id = run(
        &pool,
        &RunOptions {
            extract,
            run_type: RunType::Simulation,
        },
    )
    .await?
    .run_id;
    let ready: DateTime<Utc> =
        sqlx::query_scalar("SELECT usable_at FROM sched_sale WHERE sched_run_id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert!(ready >= at(8), "{ready}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn shared_phantom_sale_uses_both_parts(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let shop = SchedFixture { base: &f };
    let cal = shop.calendar("full").await?;
    shop.exception(cal, at(0), at(20), true).await?;
    shop.resource("one", cal, "work_center", Some(f.site.work_center))
        .await?;
    let kit = f.item("kit").await?;
    f.policy(
        kit,
        Policy {
            phantom: true,
            ..Policy::default()
        },
    )
    .await?;
    let bom = f.bom("kit", kit).await?;
    f.make(kit, bom, 1).await?;
    for (n, name) in [(1, "bolt"), (2, "nut")] {
        let part = f.item(name).await?;
        f.buy(part, 1).await?;
        f.component(bom, n, part, 1, 100).await?;
        if n == 1 {
            f.work_order("maker", part, 1, 0, 1, 2).await?;
            sqlx::query("UPDATE work_order_operation SET run_rate=1")
                .execute(&pool)
                .await?;
        } else {
            f.purchase_line(f.purchase_order(name).await?, 1, part, 1, 0, 5)
                .await?;
        }
    }
    f.sales_line(f.sales_order("sale").await?, 1, kit, 1, 0, 3)
        .await?;
    let options = ExtractOptions {
        mrp_run_id: Some(run_mrp(&pool).await?.run_id),
        material_mode: MaterialConstraintMode::On,
        horizon_end_at: at(20),
        ..shop.options()
    };
    let data = extract(&pool, &options).await?;
    let mut times = schedule(&data.snapshot)?.sale_times;
    times.sort_by_key(|row| row.2);
    assert_eq!(times.len(), 2);
    assert_eq!(times[0].0, times[1].0);
    assert_ne!(times[0].1, times[1].1);
    assert!(times[0].2 < times[1].2);
    let id = run(
        &pool,
        &RunOptions {
            extract: options,
            run_type: RunType::Simulation,
        },
    )
    .await?
    .run_id;
    let ready: DateTime<Utc> =
        sqlx::query_scalar("SELECT usable_at FROM sched_sale WHERE sched_run_id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(ready, snapshot_at() + Duration::seconds(times[1].2.0));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn receipt_at_24_uses_first_midnight(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    let need = job.requirement(0).await?;
    job.peg(
        need,
        "purchase_order_line",
        Some(job.purchase_line().await?),
        Some(292),
        false,
    )
    .await?;
    job.peg(
        need,
        "purchase_order_line",
        Some(job.purchase_line().await?),
        Some(1),
        false,
    )
    .await?;
    sqlx::query("UPDATE system_setting SET timezone = 'Atlantic/Azores'")
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO sched_site_policy (site_location_id, receiving_cutoff_time) VALUES ($1, '24:00')")
        .bind(job.f.site.id).execute(&pool).await?;
    // The first Sunday midnight is 00:00 UTC, 293 days from January 5.
    let mut options = job.options();
    options.horizon_end_at = at(295);
    let data = extract(&pool, &options).await?;
    assert_eq!(
        data.snapshot.orders[0].operations[0].material_status,
        MaterialStatus::ReadyAt(SchedTime(293 * 86400))
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn m4_schedule_uses_twenty_and_nineteen_hours(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    job.planned_order().await?;
    sqlx::raw_sql(r#"UPDATE bom_operation SET run_rate=10,operation_yield_pct=95;
        INSERT INTO bom_operation(bom_revision_id,line_number,number,work_center_id,type_id,status_id,run_rate,operation_yield_pct)
        SELECT bom_revision_id,20,'bench',work_center_id,type_id,status_id,10,90 FROM bom_operation;
        UPDATE mrp_planned_order SET quantity=171,start_qty=200;
        INSERT INTO mrp_run_operation
        SELECT p.mrp_run_id,o.bom_revision_id,o.id,row_number() OVER (ORDER BY o.line_number),o.operation_yield_pct,
               CASE WHEN o.line_number=20 THEN 95 ELSE 100 END
        FROM mrp_planned_order p JOIN bom_operation o ON o.bom_revision_id=p.bom_revision_id"#).execute(&pool).await?;
    job.publish_mrp().await?;
    let data = job.read().await?;
    let order = data
        .snapshot
        .orders
        .iter()
        .find(|o| o.operations.len() == 2)
        .ok_or("missing gear")?;
    let hours: Vec<_> = order
        .operations
        .iter()
        .map(|o| o.remaining_qty / Decimal::TEN)
        .collect();
    assert_eq!(hours, [Decimal::from(20), Decimal::from(19)]);
    let result = schedule(&data.snapshot)?;
    let mut seconds: Vec<_> = result.operations.iter().map(|o| o.run_s).collect();
    seconds.sort();
    assert!(seconds.ends_with(&[68400, 72000]), "{seconds:?}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn manual_total_overrides_the_converted_ratio(pool: PgPool) -> TestResult {
    let (_, _, options) = stocked_input(&pool, 1).await?;
    sqlx::raw_sql("UPDATE work_order SET start_qty=10,quantity=10;
 UPDATE work_order_operation_line SET ratio_numerator=1,ratio_denominator=1,quantity_per_unit=1,expected_quantity=15,consumed_quantity=10").execute(&pool).await?;
    let outcome = run(&pool, &options).await?;
    assert!(
        outcome
            .warnings
            .iter()
            .any(|w| w.contains("5 base units remaining")),
        "{:?}",
        outcome.warnings
    );
    Ok(())
}

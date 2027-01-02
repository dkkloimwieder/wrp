//! Reads the open work orders at the start of a run and names the orders that cannot start.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use mrp_core::{ExtKey, PoolNodeKey, SupplyType};
use rust_decimal::Decimal;
use sim_core::open_orders::{OpenOrderFault, OperationProgress, PartProgress, WorkProgress};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::data_set::FromBom;
use crate::{DataProblem, DataProblemCode, Error};

/// The open work orders of a run by their key.
#[derive(Default)]
pub(crate) struct OpenWork {
    pub(crate) progress: BTreeMap<ExtKey, WorkProgress>,
    /// Numbers of the orders without a unit to make.
    complete: Vec<String>,
    /// Numbers of the orders with the operations of the BOM.
    numbers: BTreeMap<ExtKey, String>,
}

impl OpenWork {
    /// Names the orders without a unit to make. `found` has those that the calculation found.
    pub(crate) fn warning(self, found: &[ExtKey]) -> Option<String> {
        let found = found.iter();
        let found = found.map(|id| self.numbers.get(id).unwrap_or(&id.0).clone());
        let texts = (
            "open work order has no unit left to make, so the simulation leaves it out",
            "open work orders have no unit left to make, so the simulation leaves them out",
        );
        let names = self.complete.iter().cloned().chain(found);
        crate::problems::named(names, texts).map(|(_, text)| text)
    }
}

#[derive(sqlx::FromRow)]
struct Order {
    id: Uuid,
    number: String,
    bom_revision_id: Option<Uuid>,
    due_date: Option<NaiveDate>,
    start_qty: Decimal,
    /// Base units of one unit of the order.
    rate: Decimal,
    /// Whether no unit is left to make.
    is_complete: bool,
    started: bool,
}

#[derive(sqlx::FromRow)]
struct Operation {
    work_order_id: Uuid,
    line_number: i32,
    bom_operation_id: Option<Uuid>,

    skipped: bool,
    difference: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Part {
    per_unit: Option<Decimal>,
    numerator: Option<Decimal>,
    denominator: Option<Decimal>,
    whole: bool,
    active: bool,
    expected: Decimal,
    rate: Decimal,
    component_yield_pct: Decimal,
    work_order_id: Uuid,
    operation: i64,
    item: String,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    bom_operation_line_id: Option<Uuid>,
    need_date: NaiveDate,

    used_qty: Decimal,
}

fn key(id: Uuid) -> ExtKey {
    ExtKey(id.to_string())
}

/// Reads the progress of every open work order with the rules of MRP and of the scheduler.
///
/// # Errors
///
/// Returns database failures.
pub(crate) async fn read(
    db: &mut PgConnection,
    timezone: &str,
    start: NaiveDate,
    snapshot_at: chrono::DateTime<chrono::Utc>,
    from_bom: &FromBom,
) -> Result<OpenWork, Error> {
    let orders: Vec<Order> = sqlx::query_as(concat!(
        "SELECT w.id, w.number, w.bom_revision_id,
                (w.required_completion_at AT TIME ZONE $2)::date AS due_date,
                w.start_qty * u.conversion_rate AS start_qty, u.conversion_rate AS rate,
                w.quantity <= w.built_quantity AS is_complete, ",
        include_str!("../../wamn-sched/src/extract/started.sql"),
        " AS started
         FROM work_order w JOIN work_order_status s ON s.id = w.status_id
         JOIN unit_of_measure u ON u.id = w.uom_id WHERE s.open"
    ))
    .bind(snapshot_at)
    .bind(timezone)
    .fetch_all(&mut *db)
    .await?;
    let (mut progress, mut complete) = (BTreeMap::new(), Vec::new());
    let mut numbers = BTreeMap::new();
    for row in orders {
        if row.is_complete {
            complete.push(row.number);
            continue;
        }
        // The stored quantities have at most 18 digits, so the product fits with a usual rate.
        let lost = from_bom
            .get(&row.id)
            .map(|units| units.saturating_mul(row.rate));
        if lost.is_some() {
            numbers.insert(key(row.id), row.number);
        }
        let order = WorkProgress {
            started: row.started,
            bom_revision_id: row.bom_revision_id.map(key),
            due_date: row.due_date,
            start_qty: row.start_qty,
            from_bom: lost,
            ..WorkProgress::default()
        };
        progress.insert(key(row.id), order);
    }
    let firm=sqlx::query_as::<_,(Uuid,Vec<Decimal>,Vec<(String,Decimal)>,Vec<Uuid>)>(
        "SELECT id,ARRAY(SELECT value::numeric FROM jsonb_array_elements_text(route_yields->'steps')),ARRAY(SELECT (key,(value->>'pct')::numeric) FROM jsonb_each(route_yields) WHERE value ? 'pct'),ARRAY(SELECT value::uuid FROM jsonb_array_elements_text(route_yields->'ids'))
         FROM mrp_firm_planned_order WHERE status='firmed' AND order_type='work' AND route_yields <> '{}'"
    ).fetch_all(&mut *db).await?;
    for (id, frozen, parts, ids) in firm {
        progress.insert(
            key(id),
            WorkProgress {
                frozen,
                frozen_ids: ids.into_iter().map(key).collect(),
                frozen_parts: parts
                    .into_iter()
                    .map(|(id, pct)| (ExtKey(id), pct))
                    .collect(),
                ..WorkProgress::default()
            },
        );
    }
    let progress_rows = wamn_mrp::progress::Progress::read(db).await?;
    let operations: Vec<Operation> = sqlx::query_as(
        "SELECT o.work_order_id,o.line_number,o.bom_operation_id,
                    NOT os.open AND os.code <> 'closed' AS skipped,
                    -- An operation with neither value has the ones of the BOM. The scheduler
                    -- cuts and rounds them in this way.
                    CASE WHEN NOT os.open THEN NULL
                         WHEN o.work_center_id <> b.work_center_id THEN 'another work center'
                         WHEN num_nonnulls(o.setup_time, o.run_rate) > 0
                              AND ceil(coalesce(o.setup_time, 0)) <> ceil(coalesce(b.setup_time, 0))
                             THEN 'another setup time'
                         WHEN num_nonnulls(o.setup_time, o.run_rate) > 0
                              AND trunc(o.run_rate, 6) * ou.conversion_rate IS DISTINCT FROM trunc(b.run_rate, 6)
                             THEN 'another run rate'
                         WHEN EXISTS (SELECT FROM sched_work_order_operation_policy p
                                      WHERE p.work_order_operation_id = o.id)
                              OR EXISTS (SELECT FROM sched_work_order_operation_resource_req r
                                         WHERE r.work_order_operation_id = o.id)
                             THEN 'other scheduling values' END AS difference
             FROM work_order w JOIN work_order_status ws ON ws.id = w.status_id
             JOIN item i ON i.id = w.item_id
             JOIN work_order_operation o ON o.work_order_id = w.id
             JOIN work_order_operation_status os ON os.id = o.status_id
             JOIN unit_of_measure ou ON ou.id=coalesce(o.uom_id,w.uom_id)
             LEFT JOIN bom_operation b ON b.id = o.bom_operation_id
             WHERE ws.open AND w.quantity>w.built_quantity
             ORDER BY o.work_order_id,o.line_number",
    )
    .fetch_all(&mut *db)
    .await?;
    for row in operations {
        if let Some(order) = progress.get_mut(&key(row.work_order_id)) {
            let post = &progress_rows.jobs[&row.work_order_id].facts.steps[order.operations.len()];
            order.operations.push(OperationProgress {
                operation_yield_pct: if post.finished {
                    Decimal::ONE_HUNDRED
                } else {
                    post.yield_pct
                },
                posted_loss: if post.finished {
                    Decimal::ZERO
                } else {
                    post.scrap
                },
                completed: post.completed,
                finished: post.finished,
                line_number: row.line_number,
                bom_operation_id: row.bom_operation_id.map(key),

                skipped: row.skipped,
                difference: row.difference,
            });
        }
    }
    let parts: Vec<Part> = sqlx::query_as(
        "SELECT o.work_order_id, o.place - 1 AS operation, l.component_yield_pct,
                l.quantity_per_unit AS per_unit,trim_scale(l.ratio_numerator) AS numerator,trim_scale(l.ratio_denominator) AS denominator, i.number AS item, l.item_id,
                w.site_location_id, l.demand_pool_id, l.bom_operation_line_id,
                coalesce(f.mrp_start_date,f.release_date,(coalesce(o.planned_start_at,w.planned_start_at) AT TIME ZONE $1)::date,$2::date) AS need_date,
                l.consumed_quantity * u.conversion_rate AS used_qty,
                coalesce(l.expected_quantity,0)*u.conversion_rate AS expected,
                y.whole_units AS whole,u.conversion_rate AS rate,os.open AND ls.open AS active
         FROM (SELECT o.id, o.work_order_id,o.planned_start_at,o.status_id,
                      row_number() OVER (PARTITION BY o.work_order_id ORDER BY o.line_number) AS place
               FROM work_order_operation o) o
         JOIN work_order w ON w.id = o.work_order_id
         JOIN work_order_status ws ON ws.id = w.status_id
         JOIN work_order_operation_line l ON l.work_order_operation_id = o.id
         JOIN work_order_operation_line_type t ON t.id = l.type_id
         JOIN item i ON i.id = l.item_id
         JOIN unit_of_measure u ON u.id = coalesce(l.uom_id, i.stock_uom_id)
         JOIN unit_of_measure_type y ON y.id=i.uom_type_id
         JOIN work_order_operation_status os ON os.id=o.status_id
         JOIN work_order_operation_line_status ls ON ls.id=l.status_id
         LEFT JOIN mrp_firm_planned_order f ON f.converted_work_order_id=w.id
         WHERE ws.open AND w.quantity > w.built_quantity AND t.code = 'input'
         ORDER BY o.work_order_id, o.place, l.line_number"
    )
    .bind(timezone)
    .bind(start)
    .fetch_all(&mut *db)
    .await?;
    for row in parts {
        if let Some(order) = progress.get_mut(&key(row.work_order_id)) {
            let index = usize::try_from(row.operation).unwrap_or(usize::MAX);
            let job = &progress_rows.jobs[&row.work_order_id];
            let input = job.work.steps[index].material_input;
            let part = mrp_core::open_job::Part {
                whole: row.whole,
                per_unit: row.per_unit.map(|n| (n * row.rate, job.facts.rate)),
                line_rate: row.rate,
                pct: row.component_yield_pct,
                expected: row.expected,
                used: row.used_qty,
                ratio: row
                    .numerator
                    .zip(row.denominator)
                    .map(|(n, d)| (n * row.rate, d * job.facts.rate)),
            };
            let open = if row.active {
                part.balance(job.facts.started, input)
            } else {
                Decimal::ZERO
            };
            order.parts.push(PartProgress {
                stored: Some(part),
                component_yield_pct: row.component_yield_pct,
                item: row.item,
                node: PoolNodeKey {
                    item_id: key(row.item_id),
                    site_location_id: key(row.site_location_id),
                    demand_pool_id: key(row.demand_pool_id),
                },
                operation: index,
                bom_operation_line_id: row.bom_operation_line_id.map(key),
                need_date: row.need_date,
                open_qty: open,
                used_qty: row.used_qty,
                total_qty: open + row.used_qty,
            });
        }
    }
    for (id, job) in progress_rows.jobs {
        if let Some(order) = progress.get_mut(&key(id)) {
            order.facts = Some(job.facts);
        }
    }
    Ok(OpenWork {
        progress,
        complete,
        numbers,
    })
}

/// Names the orders that cannot start with their reasons.
///
/// # Errors
///
/// Returns database failures.
pub(crate) async fn problems(
    db: &mut PgConnection,
    faults: &[OpenOrderFault],
) -> Result<Vec<DataProblem>, Error> {
    let ids: Vec<_> = faults
        .iter()
        .filter_map(|fault| Uuid::try_parse(&fault.id.0).ok())
        .collect();
    let numbers: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, number FROM work_order WHERE id = ANY($1)
         UNION ALL SELECT id, number FROM transfer_order_line WHERE id = ANY($1)
         UNION ALL SELECT f.id, i.number || ' for ' || f.receipt_date
         FROM mrp_firm_planned_order f JOIN item i ON i.id = f.item_id WHERE f.id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(db)
    .await?;
    let numbers: BTreeMap<_, _> = numbers
        .into_iter()
        .map(|(id, number)| (key(id), number))
        .collect();
    let of = |code, types: &[SupplyType], texts| {
        let rows = faults.iter().filter(|row| types.contains(&row.supply_type));
        let names = rows.map(|row| {
            let number = numbers.get(&row.id).unwrap_or(&row.id.0);
            format!("{number} ({})", row.reason)
        });
        DataProblem::named(code, names, texts)
    };
    let transfers = [
        SupplyType::TransferInTransit,
        SupplyType::TransferAwaitingDispatch,
    ];
    let problems = [
        of(
            DataProblemCode::OpenWorkOrders,
            &[SupplyType::WorkOrder],
            (
                "open work order cannot start the simulation",
                "open work orders cannot start the simulation",
            ),
        ),
        of(
            DataProblemCode::OpenTransferOrders,
            &transfers,
            (
                "open transfer order line cannot start the simulation",
                "open transfer order lines cannot start the simulation",
            ),
        ),
        of(
            DataProblemCode::FirmPlannedOrders,
            &[SupplyType::FirmPlannedOrder],
            (
                "firm planned order cannot start the simulation",
                "firm planned orders cannot start the simulation",
            ),
        ),
    ];
    Ok(problems.into_iter().flatten().collect())
}

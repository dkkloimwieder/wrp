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
    work_order_id: Uuid,
    operation_id: Uuid,
    id: Uuid,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    need_date: NaiveDate,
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
    let firm = sqlx::query_as::<_, (Uuid, Uuid, Decimal)>(
        "SELECT f.id,o.bom_operation_id,o.operation_yield_pct
         FROM mrp_firm_planned_order f JOIN mrp_firm_operation o ON o.firm_planned_order_id=f.id
         WHERE f.status='firmed' ORDER BY f.id,o.position",
    )
    .fetch_all(&mut *db)
    .await?;
    for (id, op, pct) in firm {
        let order = progress.entry(key(id)).or_default();
        order.frozen.push(pct);
        order.frozen_ids.push(key(op));
    }
    #[derive(sqlx::FromRow)]
    struct Saved {
        id: Uuid,
        firm_planned_order_id: Uuid,
        consuming_operation_id: Option<Uuid>,
        item_id: Uuid,
        site_location_id: Uuid,
        demand_pool_id: Uuid,
        need_date: NaiveDate,
        quantity: Decimal,
        numerator: Option<Decimal>,
        denominator: Option<Decimal>,
        variable_consumption: bool,
        component_yield_pct: Decimal,
    }
    let saved=sqlx::query_as::<_,Saved>(
        "SELECT l.*,trim_scale(l.ratio_numerator) AS numerator,trim_scale(l.ratio_denominator) AS denominator
         FROM mrp_firm_planned_order f JOIN mrp_firm_planned_order_line l ON l.firm_planned_order_id=f.id
         WHERE f.status='firmed' AND l.line_type='component' ORDER BY f.id,l.line_number"
    ).fetch_all(&mut *db).await?;
    for line in saved {
        let order = progress.entry(key(line.firm_planned_order_id)).or_default();
        order.parts.push(PartProgress {
            id: key(line.id),
            operation: line.consuming_operation_id.map(key),
            node: PoolNodeKey {
                item_id: key(line.item_id),
                site_location_id: key(line.site_location_id),
                demand_pool_id: key(line.demand_pool_id),
            },
            need_date: line.need_date,
            open_qty: line.quantity,
            total_qty: line.quantity,
            used_qty: Decimal::ZERO,
            stored: None,
            factors: line
                .numerator
                .zip(line.denominator)
                .map(|(numerator, denominator)| sim_core::engine::PartUse {
                    numerator,
                    denominator,
                    variable: line.variable_consumption,
                    yield_factor: line.component_yield_pct / Decimal::ONE_HUNDRED,
                }),
        });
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
    use sqlx::{FromRow as _, Row as _};
    let positions: BTreeMap<_, _> = progress_rows
        .jobs
        .values()
        .flat_map(|job| {
            job.ids
                .iter()
                .enumerate()
                .map(|(position, &id)| (id, position))
        })
        .collect();
    for line in progress_rows.parts(db, timezone, start).await? {
        if line.row.try_get::<Option<Uuid>, _>("item_id")?.is_none() {
            continue;
        }
        let row = Part::from_row(&line.row)?;
        if let Some(order) = progress.get_mut(&key(row.work_order_id)) {
            let index = positions[&row.operation_id];
            let part = line.part.ok_or(sqlx::Error::RowNotFound)?;
            let open = if line.row.try_get::<bool, _>("active")? {
                line.quantity.unwrap_or_default()
            } else {
                Decimal::ZERO
            };
            let (numerator, denominator) = part.factors(order.start_qty);
            order.parts.push(PartProgress {
                id: key(row.id),
                factors: Some(sim_core::engine::PartUse {
                    numerator,
                    denominator,
                    variable: line.row.try_get("variable_consumption")?,
                    yield_factor: part.pct / Decimal::ONE_HUNDRED,
                }),
                stored: Some(part),
                node: PoolNodeKey {
                    item_id: key(row.item_id),
                    site_location_id: key(row.site_location_id),
                    demand_pool_id: key(row.demand_pool_id),
                },
                operation: order.operations[index].bom_operation_id.clone(),
                need_date: row.need_date,
                open_qty: open,
                used_qty: part.used,
                total_qty: open + part.used,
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

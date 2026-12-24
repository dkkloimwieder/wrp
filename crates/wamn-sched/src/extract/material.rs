//! External material readiness and dependencies on scheduled supplies.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use sched_core::{EdgeLag, MaterialStatus, OpKey, OrderRef, PrecedenceEdge, SchedOrder};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::{Clock, Extracted, MaterialScope};
use crate::{
    Error,
    convert::{key, uuid},
    error,
};

#[derive(sqlx::FromRow)]
struct Input {
    order_type: String,
    order_id: Uuid,
    operation_id: Option<Uuid>,
    line: String,
    part: Option<String>,
    growth: Option<(String, String)>,
    lot: Option<(String, String, String)>,
    lot_operation_id: Option<Uuid>,
    has_unassigned: Option<bool>,
    supply_type: Option<String>,
    supply_id: Option<Uuid>,
    uncertain: bool,
    ready_at: Option<DateTime<Utc>>,
}

/// Number leaves as in `wamn_mrp::firm::freeze_lines`. Conversion keeps
/// those line numbers even when a component falls back to the first step.
async fn inputs(
    db: &mut PgConnection,
    run: Uuid,
    timezone: &str,
    work_steps: &[Uuid],
    scope: MaterialScope,
) -> Result<Vec<Input>, sqlx::Error> {
    sqlx::query_as(
        "WITH RECURSIVE needs AS (
             -- MRP counts uncertain pegs as uncovered. For scheduled supplies
             -- the precedence edge determines when those units are ready.
             SELECT r.*, (
                 SELECT sum(p.pegged_qty) FROM mrp_pegging p
                 WHERE p.mrp_run_id = r.mrp_run_id AND p.requirement_id = r.id
             ) AS assigned_qty
             FROM mrp_requirement r
             LEFT JOIN mrp_planned_order o ON o.mrp_run_id = r.mrp_run_id AND o.id = r.demand_planned_order_id
             WHERE r.mrp_run_id = $1
               AND (r.demand_work_order_operation_line_id IS NOT NULL
                    OR r.demand_firm_planned_order_line_id IS NOT NULL OR o.order_type = 'work')
         ), leaves AS (
             -- Phantom parents roll up their children. An empty expansion
             -- has neither pegs nor an uncovered quantity.
             SELECT r.* FROM needs r
             WHERE NOT EXISTS (SELECT 1 FROM needs child WHERE child.parent_requirement_id = r.id)
               AND (r.uncovered_qty > 0 OR r.assigned_qty IS NOT NULL)
         ), planned AS (
             SELECT r.*, row_number() OVER (PARTITION BY demand_planned_order_id ORDER BY id) AS line_number
             FROM leaves r WHERE demand_planned_order_id IS NOT NULL
         ), planned_operations AS (
             -- For expiry, each phantom leaf belongs to the step that uses the kit.
             SELECT r.id, b.bom_operation_id
             FROM needs r JOIN bom_operation_line b ON b.id = r.bom_operation_line_id
             WHERE r.demand_planned_order_id IS NOT NULL AND r.parent_requirement_id IS NULL
             UNION ALL
             SELECT child.id, parent.bom_operation_id
             FROM planned_operations parent JOIN needs child ON child.parent_requirement_id = parent.id
         ), components AS (
             SELECT c.id, c.converted_work_order_id, l.line_number, l.item_id, l.bom_operation_line_id,
                    coalesce(r.id, p.id) AS comparison_id,
                    coalesce(leaf.id, r.id, p.id) AS need_id
             FROM mrp_firm_planned_order c
             JOIN mrp_firm_planned_order_line l ON l.firm_planned_order_id = c.id
             LEFT JOIN needs r ON r.demand_firm_planned_order_line_id = l.id AND r.parent_requirement_id IS NULL
             LEFT JOIN leaves leaf ON leaf.demand_firm_planned_order_line_id = l.id
             LEFT JOIN planned p ON p.mrp_run_id = c.origin_run_id AND p.demand_planned_order_id = c.origin_planned_order_id
                                AND p.line_number = l.line_number
             WHERE c.status <> 'cancelled' AND l.line_type = 'component'
         ), inputs AS (
             SELECT 'work_order' AS order_type, o.work_order_id AS order_id, o.id AS operation_id,
                    l.number AS line, l.item_id,
                    CASE WHEN n.id IS NOT NULL THEN coalesce(leaf.id, r.id, c.need_id) END AS need_id,
                    CASE WHEN q.remaining > n.required_qty
                         THEN ROW(trim_scale(q.remaining)::text, trim_scale(n.required_qty)::text) END AS growth
             FROM work_order_operation_line l
             JOIN work_order_operation o ON o.id = l.work_order_operation_id
             JOIN work_order_operation_line_type t ON t.id = l.type_id
             JOIN work_order_operation_line_status s ON s.id = l.status_id
             LEFT JOIN item i ON i.id = l.item_id
             LEFT JOIN unit_of_measure u ON u.id = l.uom_id AND u.uom_type_id = i.uom_type_id
             CROSS JOIN LATERAL (SELECT l.expected_quantity * (1 + l.scrap_allowance_rate) AS gross) g
             CROSS JOIN LATERAL (SELECT round((g.gross - l.consumed_quantity) * u.conversion_rate, 6) AS remaining) q
             -- Compare the line itself, but keep every material leaf for coverage.
             LEFT JOIN needs r ON r.demand_work_order_operation_line_id = l.id AND r.parent_requirement_id IS NULL
             LEFT JOIN leaves leaf ON leaf.demand_work_order_operation_line_id = l.id
             LEFT JOIN components c ON c.converted_work_order_id = o.work_order_id
                  AND c.line_number = l.line_number AND c.item_id = l.item_id
                  -- Conversion uses the matching BOM operation or the first step.
                  AND o.id = (SELECT step.id FROM work_order_operation step
                              LEFT JOIN bom_operation_line b ON b.id = c.bom_operation_line_id
                                   AND b.bom_operation_id = step.bom_operation_id
                              WHERE step.work_order_id = c.converted_work_order_id
                              ORDER BY b.id NULLS LAST, step.line_number LIMIT 1)
             LEFT JOIN needs n ON n.id = coalesce(r.id, c.comparison_id)
                  AND n.item_id = l.item_id AND n.demand_pool_id = l.demand_pool_id
             WHERE o.id = ANY($3) AND t.code = 'input' AND s.open
               AND l.item_id IS NOT NULL AND g.gross > l.consumed_quantity
               -- Match MRP. Only a representable gross can be exhausted by rounding.
               AND (q.remaining IS DISTINCT FROM 0
                    OR round(g.gross * u.conversion_rate, 6) = 0)
             UNION ALL
             SELECT 'firm_planned_order', c.id, b.bom_operation_id,
                    c.id || '/' || c.line_number, c.item_id, c.need_id, NULL::record
             FROM components c LEFT JOIN bom_operation_line b ON b.id = c.bom_operation_line_id
             WHERE c.converted_work_order_id IS NULL
             UNION ALL
             SELECT 'planned_order', p.demand_planned_order_id, b.bom_operation_id, p.id::text, p.item_id, p.id, NULL::record
             FROM planned p LEFT JOIN bom_operation_line b ON b.id = p.bom_operation_line_id
             WHERE NOT EXISTS (SELECT 1 FROM mrp_firm_planned_order c
                               WHERE c.origin_run_id = p.mrp_run_id AND c.origin_planned_order_id = p.demand_planned_order_id)
         )
         SELECT i.*, part.number AS part, op.bom_operation_id AS lot_operation_id,
                CASE WHEN lot.expiration_at < 'infinity' THEN ROW(lot.id, item.number::text, lot.expiration_at::text) END AS lot,
                r.required_qty > coalesce(r.assigned_qty, 0) AS has_unassigned,
                CASE WHEN c.status = 'converted' THEN c.order_type || '_order'
                     WHEN c.id IS NOT NULL THEN 'firm_planned_order'
                     ELSE u.supply_type END AS supply_type,
                coalesce(c.converted_work_order_id, c.converted_purchase_order_id, c.converted_transfer_order_id,
                         c.id, u.work_order_id, u.planned_order_id, u.purchase_order_line_id,
                         u.purchase_order_line_release_id, u.transfer_order_line_id) AS supply_id,
                (p.supply_uncertain OR c.status = 'cancelled') IS TRUE AS uncertain,
                (p.effective_avail_date + coalesce(s.receiving_cutoff_time, time '00:00'))
                    AT TIME ZONE $2::text AS ready_at
         FROM inputs i LEFT JOIN leaves r ON r.id = i.need_id
         LEFT JOIN item part ON $4 AND part.id = coalesce(r.item_id, i.item_id)
         LEFT JOIN planned_operations op ON i.order_type = 'planned_order' AND op.id = i.need_id
         LEFT JOIN mrp_pegging p ON p.mrp_run_id = $1 AND p.requirement_id = r.id
         LEFT JOIN mrp_supply u ON u.mrp_run_id = p.mrp_run_id AND u.id = p.supply_id
         LEFT JOIN inventory inv ON inv.id = u.inventory_id
         LEFT JOIN lot ON lot.id = coalesce(u.lot_id, inv.lot_id)
         LEFT JOIN item ON item.id = lot.item_id
         LEFT JOIN mrp_firm_planned_order c
              ON c.id = u.firm_planned_order_id
              OR (c.origin_run_id = u.mrp_run_id AND c.origin_planned_order_id = u.planned_order_id)
         LEFT JOIN sched_site_policy s ON s.site_location_id = r.site_location_id
         -- Even an empty phantom can grow after MRP.
         WHERE i.need_id IS NULL OR r.id IS NOT NULL OR i.growth IS NOT NULL
         ORDER BY i.order_type, i.order_id, i.operation_id, i.line, i.need_id, p.id",
    )
    .bind(run)
    .bind(timezone)
    .bind(work_steps)
    .bind(scope == MaterialScope::Order)
    .fetch_all(db)
    .await
}

fn order_ref(order_type: &str, id: Uuid) -> Option<OrderRef> {
    match order_type {
        "work_order" => Some(OrderRef::WorkOrder(key(id))),
        "firm_planned_order" => Some(OrderRef::FirmPlannedOrder(key(id))),
        "planned_order" => Some(OrderRef::PlannedOrder(key(id))),
        _ => None,
    }
}

// Read the full route. A finished or running step can be absent from the snapshot.
async fn started_orders(
    db: &mut PgConnection,
    clock: Clock,
    work_steps: &[Uuid],
) -> sqlx::Result<BTreeSet<Uuid>> {
    let ids = sqlx::query_scalar(
        "SELECT DISTINCT w.id
         FROM work_order w
         JOIN work_order_operation o ON o.work_order_id = w.id
         JOIN work_order_operation_status s ON s.id = o.status_id
         LEFT JOIN production_execution_operation e ON e.work_order_operation_id = o.id
         WHERE w.id IN (SELECT work_order_id FROM work_order_operation WHERE id = ANY($1))
           AND (w.built_quantity > 0 OR e.completed_quantity > 0
                OR e.started_at <= $2 OR e.ended_at <= $2
                -- The open flag controls planning. Only the code describes progress.
                OR s.code IN ('started', 'in_progress', 'closed')
                -- Match MRP even when the input has no remaining demand.
                OR EXISTS (
                    SELECT FROM work_order_operation_line l
                    JOIN work_order_operation_line_type t ON t.id = l.type_id
                    WHERE l.work_order_operation_id = o.id
                      AND t.code = 'input' AND l.consumed_quantity > 0
                ))",
    )
    .bind(work_steps)
    .bind(clock.snapshot_at)
    .fetch_all(db)
    .await?;
    Ok(ids.into_iter().collect())
}

pub(super) async fn load(
    db: &mut PgConnection,
    clock: Clock,
    mrp_run_id: Uuid,
    scope: MaterialScope,
    data: &mut Extracted,
) -> Result<(), Error> {
    let mut steps = BTreeMap::new();
    let mut last = BTreeMap::new();
    let mut work_steps = Vec::new();
    for order in &mut data.snapshot.orders {
        if matches!(order.order_ref, OrderRef::WorkOrder(_)) {
            for op in &order.operations {
                work_steps.push(uuid(&op.op_id)?);
            }
        }
        if let Some(op) = order.operations.last() {
            last.insert(order.order_ref.clone(), op.op_id.clone());
            steps.insert(order.order_ref.clone(), &mut order.operations);
        }
    }
    let started = if scope == MaterialScope::Order && !work_steps.is_empty() {
        started_orders(db, clock, &work_steps).await?
    } else {
        BTreeSet::new()
    };
    let ejected: BTreeMap<_, _> = data
        .ejected_orders
        .iter()
        .map(|e| (&e.order.order_ref, &e.order.durable_key))
        .collect();
    let mut edges = BTreeSet::new();
    let mut warned = BTreeSet::new();
    for input in inputs(db, mrp_run_id, &data.planning_timezone, &work_steps, scope).await? {
        let owner = order_ref(&input.order_type, input.order_id)
            .ok_or_else(|| error::unknown("material order type", &input.order_type))?;
        let Some(ops) = steps.get_mut(&owner) else {
            continue;
        };
        let operation_index = |id| {
            let source = key(id);
            ops.iter().position(|op| op.op_id == source).unwrap_or(0)
        };
        let index = input.operation_id.map_or(0, operation_index);
        if data.snapshot.config.material_mode == sched_core::MaterialConstraintMode::On
            && let Some((id, item, expiration_at)) = input.lot
        {
            let consumer = input.lot_operation_id.map_or(index, operation_index);
            data.lots
                .entry(OpKey {
                    order_ref: owner.clone(),
                    op_id: ops[consumer].op_id.clone(),
                })
                .or_default()
                .insert(super::Lot {
                    id,
                    item,
                    expiration_at,
                });
        }
        let op = &ops[index];
        let consumer = || OpKey {
            order_ref: owner.clone(),
            op_id: op.op_id.clone(),
        };
        if let Some((remaining, required)) = &input.growth {
            if warned.insert((consumer(), input.line.clone())) {
                data.warnings.push(format!(
                    "Input {} of operation {} has {remaining} base units remaining. MRP run {mrp_run_id} required {required}. MRP must run again.",
                    input.line, op.durable_key
                ));
            }
        } else if input.has_unassigned.is_none() && warned.insert((consumer(), input.line.clone()))
        {
            data.warnings.push(format!(
                "Input {} of operation {} is missing from MRP run {mrp_run_id}.",
                input.line, op.durable_key
            ));
        }

        let supply = input
            .supply_type
            .as_deref()
            .zip(input.supply_id)
            .and_then(|(order_type, id)| order_ref(order_type, id));
        let rejected = supply.as_ref().and_then(|s| ejected.get(s));
        let production = supply.as_ref().and_then(|s| last.get_key_value(s));
        // A scheduled supplier determines readiness even for an uncertain peg.
        // Only on-hand stock can be ready without a date or a supplying operation.
        let external = rejected.is_none() && production.is_none();
        let unavailable = input.growth.is_some()
            || input.has_unassigned != Some(false)
            || (external
                && (input.uncertain
                    || (input.ready_at.is_none()
                        && input.supply_type.as_deref() != Some("inventory"))));

        // Only readiness and supply dependencies apply twice. The input,
        // its warnings and its lot still belong to the consuming operation.
        let upfront = scope == MaterialScope::Order
            && !(matches!(owner, OrderRef::WorkOrder(_)) && started.contains(&input.order_id));
        let first = (upfront && index != 0).then_some(0);
        for target in std::iter::once(index).chain(first) {
            let op = &mut ops[target];
            let successor = || OpKey {
                order_ref: owner.clone(),
                op_id: op.op_id.clone(),
            };
            let status = &mut op.material_status;
            if unavailable || rejected.is_some() {
                *status = MaterialStatus::UnknownBlocked;
            }
            if upfront
                && unavailable
                && let Some(part) = &input.part
            {
                data.unavailable_parts
                    .entry(successor())
                    .or_default()
                    .insert(part.clone());
            }
            if let Some(&key) = rejected {
                data.ejected_supplies
                    .entry(successor())
                    .or_default()
                    .insert(key.clone());
            } else if let Some((supply, end)) = production {
                edges.insert((
                    OpKey {
                        order_ref: supply.clone(),
                        op_id: end.clone(),
                    },
                    successor(),
                ));
            } else if !input.uncertain
                && let Some(at) = input.ready_at
            {
                let ready = clock.to_sched(at)?;
                *status = match *status {
                    MaterialStatus::NotRequired => MaterialStatus::ReadyAt(ready),
                    MaterialStatus::ReadyAt(old) => MaterialStatus::ReadyAt(old.max(ready)),
                    MaterialStatus::UnknownBlocked => MaterialStatus::UnknownBlocked,
                };
            }
        }
    }
    if !edges.is_empty() {
        let supplies = edges.iter().map(|(pred, _)| &pred.order_ref).collect();
        let lags = lags(db, &data.snapshot.orders, &supplies).await?;
        for (predecessor, successor) in edges {
            data.snapshot.precedence_edges.push(PrecedenceEdge {
                lag: lags[&predecessor.order_ref].clone(),
                predecessor: predecessor.into(),
                successor: successor.into(),
            });
        }
    }
    Ok(())
}

/// Count working days after the first open day on or after receipt.
async fn lags(
    db: &mut PgConnection,
    orders: &[SchedOrder],
    supplies: &BTreeSet<&OrderRef>,
) -> Result<BTreeMap<OrderRef, EdgeLag>, Error> {
    let mut items = Vec::new();
    let mut sites = Vec::new();
    let mut firm_planned_orders = Vec::new();
    let mut refs = Vec::new();
    for order in orders {
        if supplies.contains(&order.order_ref) {
            items.push(uuid(&order.item_id)?);
            sites.push(uuid(&order.site_location_id)?);
            firm_planned_orders.push(match &order.order_ref {
                OrderRef::FirmPlannedOrder(id) => Some(uuid(id)?),
                _ => None,
            });
            refs.push(order.order_ref.clone());
        }
    }
    let rows = sqlx::query(
        "SELECT l.number, cal.id AS calendar_id, s.site,
                CASE WHEN c.id IS NULL THEN coalesce(p.gr_processing_days, 0)
                     ELSE (SELECT greatest(0, count(*) - 1)
                           FROM generate_series(c.receipt_date::timestamp, c.available_date::timestamp,
                                                interval '1 day') d
                           LEFT JOIN calendar_exception e ON e.calendar_id = cal.id
                                AND e.exception_date = d::date
                           WHERE coalesce(e.working_day,
                               cal.workday_mask & (1 << (extract(isodow FROM d)::int - 1)) <> 0))
                END AS days
         FROM unnest($1::uuid[], $2::uuid[], $3::uuid[]) WITH ORDINALITY s(item, site, firm_planned_order, n)
         JOIN location l ON l.id = s.site
         LEFT JOIN location_calendar lc ON lc.site_location_id = s.site
         LEFT JOIN calendar cal ON cal.id = lc.calendar_id AND cal.active
         LEFT JOIN item_planning_policy p ON p.item_id = s.item AND p.site_location_id = s.site
         LEFT JOIN mrp_firm_planned_order c ON c.id = s.firm_planned_order ORDER BY s.n",
    )
    .bind(items)
    .bind(sites)
    .bind(firm_planned_orders)
    .fetch_all(db)
    .await?;
    let mut result = BTreeMap::new();
    for (order, row) in refs.into_iter().zip(rows) {
        let site = row.try_get("number")?;
        if row.try_get::<Option<Uuid>, _>("calendar_id")?.is_none() {
            return Err(error::missing_calendar("site", site));
        }
        let days: i64 = row.try_get("days")?;
        result.insert(
            order,
            EdgeLag::WorkingDays {
                site_day_table_id: key(row.try_get("site")?),
                days: u32::try_from(days).map_err(|_| error::quantity(site))?,
            },
        );
    }
    Ok(result)
}

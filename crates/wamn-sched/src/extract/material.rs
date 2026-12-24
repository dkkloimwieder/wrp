//! External material readiness and dependencies on scheduled supplies.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use sched_core::{
    EdgeLag, ExtKey, MaterialConstraintMode, MaterialStatus, NodeKey, OpKey, OrderRef,
    PrecedenceEdge, SchedTime, SchedulingSnapshot, TransferRef,
};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::{Clock, Extracted, Lot, MaterialScope, Receipt, cycles};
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

/// Identifiers of the nodes whose requirements the query reads.
#[derive(Default)]
struct Consumers {
    work_steps: Vec<Uuid>,
    planned_transfers: Vec<Uuid>,
    firm_planned_transfers: Vec<Uuid>,
    transfer_lines: Vec<Uuid>,
}

/// Number leaves as in `wamn_mrp::firm::freeze_lines`. Conversion keeps
/// those line numbers even when a component falls back to the first step.
async fn inputs(
    db: &mut PgConnection,
    run: Uuid,
    timezone: &str,
    consumers: &Consumers,
    scope: MaterialScope,
) -> Result<Vec<Input>, sqlx::Error> {
    sqlx::query_as(
        "WITH RECURSIVE needs AS (
             -- MRP counts uncertain pegs as uncovered. For scheduled supplies
             -- the precedence edge determines when those units are ready.
             SELECT r.*, o.order_type AS planned_type, (
                 SELECT sum(p.pegged_qty) FROM mrp_pegging p
                 WHERE p.mrp_run_id = r.mrp_run_id AND p.requirement_id = r.id
             ) AS assigned_qty
             FROM mrp_requirement r
             LEFT JOIN mrp_planned_order o ON o.mrp_run_id = r.mrp_run_id AND o.id = r.demand_planned_order_id
             WHERE r.mrp_run_id = $1
               AND (r.demand_work_order_operation_line_id IS NOT NULL
                    OR r.demand_firm_planned_order_line_id IS NOT NULL
                    OR r.demand_transfer_order_line_id IS NOT NULL OR o.order_type IN ('work', 'transfer'))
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
             SELECT c.id, c.order_type, c.converted_work_order_id, c.converted_transfer_order_id, l.line_number, l.item_id, l.bom_operation_line_id,
                    coalesce(r.id, p.id) AS comparison_id,
                    coalesce(leaf.id, r.id, p.id) AS need_id
             FROM mrp_firm_planned_order c
             JOIN mrp_firm_planned_order_line l ON l.firm_planned_order_id = c.id
             LEFT JOIN needs r ON r.demand_firm_planned_order_line_id = l.id AND r.parent_requirement_id IS NULL
             LEFT JOIN leaves leaf ON leaf.demand_firm_planned_order_line_id = l.id
             LEFT JOIN planned p ON p.mrp_run_id = c.origin_run_id AND p.demand_planned_order_id = c.origin_planned_order_id
                                AND p.line_number = l.line_number
             WHERE c.status <> 'cancelled'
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
             WHERE c.order_type = 'work' AND c.converted_work_order_id IS NULL
             UNION ALL
             SELECT 'planned_order', p.demand_planned_order_id, b.bom_operation_id, p.id::text, p.item_id, p.id, NULL::record
             FROM planned p LEFT JOIN bom_operation_line b ON b.id = p.bom_operation_line_id
             WHERE p.planned_type = 'work'
               AND NOT EXISTS (SELECT 1 FROM mrp_firm_planned_order c
                               WHERE c.origin_run_id = p.mrp_run_id AND c.origin_planned_order_id = p.demand_planned_order_id)
             -- A transfer without a dispatch requirement still gives a row.
             UNION ALL
             SELECT 'planned_transfer', t.id, NULL::uuid, '', r.item_id, coalesce(p.id, r.id), NULL::record
             FROM unnest($5::uuid[]) t(id)
             LEFT JOIN needs r ON r.demand_planned_order_id = t.id AND r.parent_requirement_id IS NULL
             LEFT JOIN planned p ON p.demand_planned_order_id = t.id
             UNION ALL
             SELECT 'firm_planned_transfer', t.id, NULL::uuid, '', c.item_id, c.need_id, NULL::record
             FROM unnest($6::uuid[]) t(id) LEFT JOIN components c ON c.id = t.id
             UNION ALL
             SELECT 'transfer', l.id, NULL::uuid, '', l.item_id,
                    CASE WHEN n.id IS NOT NULL THEN coalesce(leaf.id, r.id, c.need_id) END,
                    CASE WHEN q.remaining > n.required_qty
                         THEN ROW(trim_scale(q.remaining)::text, trim_scale(n.required_qty)::text) END
             FROM transfer_order_line l
             JOIN transfer_order h ON h.id = l.transfer_order_id
             JOIN unit_of_measure u ON u.id = l.uom_id
             CROSS JOIN LATERAL (
                 SELECT round((l.quantity - l.fulfilled_quantity) * u.conversion_rate, 6) AS remaining
             ) q
             LEFT JOIN needs r ON r.demand_transfer_order_line_id = l.id AND r.parent_requirement_id IS NULL
             LEFT JOIN leaves leaf ON leaf.demand_transfer_order_line_id = l.id
             -- Conversion puts the whole quantity on line 1.
             LEFT JOIN components c ON c.converted_transfer_order_id = l.transfer_order_id
                  AND l.line_number = 1 AND c.item_id = l.item_id
             LEFT JOIN needs n ON n.id = coalesce(r.id, c.comparison_id)
                  AND n.item_id = l.item_id AND n.demand_pool_id = l.demand_pool_id
                  AND n.site_location_id = h.src_site_location_id
             WHERE l.id = ANY($7)
         ), moved AS (
             -- Lines with units on their way, and the day on which the site can use them.
             SELECT l.id, CASE WHEN l.line_number = 1 THEN l.transfer_order_id END AS converted_id,
                    l.item_id, l.demand_pool_id, day.available_date,
                    round(l.fulfilled_quantity * u.conversion_rate, 6) AS fulfilled,
                    round(greatest(0, l.quantity - l.fulfilled_quantity) * u.conversion_rate, 6) AS remaining
             FROM transfer_order_line l
             JOIN transfer_order h ON h.id = l.transfer_order_id
             JOIN item i ON i.id = l.item_id
             JOIN unit_of_measure u ON u.id = l.uom_id AND u.uom_type_id = i.uom_type_id
             JOIN mrp_run run ON run.id = $1
             JOIN location_calendar lc ON lc.site_location_id = h.dst_site_location_id
             JOIN calendar cal ON cal.id = lc.calendar_id AND cal.active
             LEFT JOIN item_planning_policy policy
                  ON policy.item_id = l.item_id AND policy.site_location_id = h.dst_site_location_id
             CROSS JOIN LATERAL (
                 SELECT CASE WHEN h.delivery_at BETWEEN '4700-01-01 BC' AND '262000-01-01'
                             THEN (h.delivery_at AT TIME ZONE $2)::date END AS date,
                        coalesce(policy.gr_processing_days, 0) AS processing
             ) delivery
             CROSS JOIN LATERAL (
                 -- MRP takes the n-th working day after the delivery, or the first one from it for zero.
                 SELECT d::date AS available_date
                 FROM generate_series((delivery.date + (processing > 0)::int)::timestamp,
                                      (delivery.date + least(processing * 7 + 366, 3660))::timestamp,
                                      interval '1 day') d
                 LEFT JOIN calendar_exception e ON e.calendar_id = cal.id AND e.exception_date = d::date
                 WHERE coalesce(e.working_day,
                     cal.workday_mask & (1 << (extract(isodow FROM d)::int - 1)) <> 0)
                 ORDER BY d OFFSET greatest(processing - 1, 0) LIMIT 1
             ) day
             -- As in MRP, an overdue delivery date says nothing about the arrival.
             WHERE l.fulfilled_quantity > 0
               AND delivery.date >= (run.snapshot_at AT TIME ZONE $2)::date
         ), moved_supplies AS (
             SELECT u.id, m.available_date, m.fulfilled, m.remaining
             FROM moved m JOIN mrp_supply u ON u.mrp_run_id = $1 AND u.transfer_order_line_id = m.id
                  AND u.supply_type = 'transfer_awaiting_dispatch'
             UNION ALL
             SELECT u.id, m.available_date, m.fulfilled, m.remaining
             FROM moved m JOIN mrp_firm_planned_order c ON c.converted_transfer_order_id = m.converted_id
                  AND c.item_id = m.item_id AND c.demand_pool_id = m.demand_pool_id
             JOIN mrp_supply u ON u.mrp_run_id = $1 AND u.firm_planned_order_id = c.id
             UNION ALL
             SELECT u.id, m.available_date, m.fulfilled, m.remaining
             FROM moved m JOIN mrp_firm_planned_order c ON c.converted_transfer_order_id = m.converted_id
                  AND c.item_id = m.item_id AND c.demand_pool_id = m.demand_pool_id AND c.origin_run_id = $1
             JOIN mrp_supply u ON u.mrp_run_id = $1 AND u.planned_order_id = c.origin_planned_order_id
         ), on_the_way AS (
             -- The units that left after the MRP run cover the earliest needs.
             SELECT covered.id, covered.available_date
             FROM (
                 SELECT p.id, s.available_date, least(s.fulfilled, dispatch.required_qty - s.remaining) AS qty,
                        sum(p.pegged_qty) OVER (PARTITION BY s.id ORDER BY need.need_date, need.id, p.id) AS total
                 FROM moved_supplies s
                 JOIN mrp_requirement dispatch ON dispatch.mrp_run_id = $1 AND dispatch.enables_supply_id = s.id
                      AND dispatch.parent_requirement_id IS NULL
                 JOIN mrp_pegging p ON p.mrp_run_id = $1 AND p.supply_id = s.id
                 JOIN mrp_requirement need ON need.mrp_run_id = $1 AND need.id = p.requirement_id
             ) covered WHERE covered.total <= covered.qty
         )
         SELECT i.*, part.number AS part, op.bom_operation_id AS lot_operation_id,
                CASE WHEN lot.expiration_at < 'infinity' THEN ROW(lot.id, item.number::text, lot.expiration_at::text) END AS lot,
                r.required_qty > coalesce(r.assigned_qty, 0) AS has_unassigned,
                CASE WHEN way.id IS NOT NULL THEN 'transfer_in_transit'
                     WHEN c.status = 'converted' THEN c.order_type || '_order'
                     WHEN c.id IS NOT NULL THEN 'firm_planned_order'
                     ELSE u.supply_type END AS supply_type,
                coalesce(c.converted_work_order_id, c.converted_purchase_order_id,
                         (SELECT l.id FROM transfer_order_line l
                          WHERE l.transfer_order_id = c.converted_transfer_order_id AND l.line_number = 1
                            AND l.item_id = c.item_id AND l.demand_pool_id = c.demand_pool_id),
                         c.converted_transfer_order_id, c.id, u.work_order_id, u.planned_order_id, u.purchase_order_line_id,
                         u.purchase_order_line_release_id, u.transfer_order_line_id) AS supply_id,
                way.id IS NULL AND (p.supply_uncertain OR c.status = 'cancelled') IS TRUE AS uncertain,
                (coalesce(way.available_date, p.effective_avail_date) + coalesce(s.receiving_cutoff_time, time '00:00'))
                    AT TIME ZONE $2::text AS ready_at
         FROM inputs i LEFT JOIN leaves r ON r.id = i.need_id
         LEFT JOIN item part ON $4 AND part.id = coalesce(r.item_id, i.item_id)
         LEFT JOIN planned_operations op ON i.order_type = 'planned_order' AND op.id = i.need_id
         LEFT JOIN mrp_pegging p ON p.mrp_run_id = $1 AND p.requirement_id = r.id
         LEFT JOIN on_the_way way ON way.id = p.id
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
    .bind(&consumers.work_steps)
    .bind(scope == MaterialScope::Order)
    .bind(&consumers.planned_transfers)
    .bind(&consumers.firm_planned_transfers)
    .bind(&consumers.transfer_lines)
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

/// The operation or transfer that needs the goods.
#[derive(Debug, Clone)]
pub(super) enum Consumer {
    /// One step of an order. Without a step, use the first one.
    Order(OrderRef, Option<ExtKey>),
    /// The dispatch of a transfer.
    Transfer(TransferRef),
}

/// The source of the goods.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Supply {
    /// Stock on hand, ready without a date.
    Inventory,
    /// Production. Outside the schedule, only its date counts.
    Order(OrderRef),
    /// A transfer that awaits dispatch. Outside the schedule, only its date counts.
    Transfer(TransferRef),
    /// A purchase, goods in transit or no supply at all.
    External,
}

/// One assigned supply of an input or a dispatch.
#[derive(Debug, Clone)]
pub(super) struct MaterialRow {
    pub(super) consumer: Consumer,
    /// Input line for warnings, empty for a transfer.
    pub(super) line: String,
    /// Item number for messages with order scope.
    pub(super) part: Option<String>,
    /// Remaining and planned quantity, if the need has grown since MRP.
    pub(super) growth: Option<(String, String)>,
    pub(super) lot: Option<Lot>,
    /// The step that uses the lot, if it is not the consumer.
    pub(super) lot_operation: Option<ExtKey>,
    /// Whether a part of the need has no supply. None if MRP does not know the need.
    pub(super) has_unassigned: Option<bool>,
    pub(super) supply: Supply,
    pub(super) uncertain: bool,
    /// Date of the supply with goods processing.
    pub(super) ready_at: Option<SchedTime>,
}

/// Facts about the run that the rows do not contain.
#[derive(Debug)]
pub(super) struct Context<'a> {
    pub(super) mrp_run_id: Uuid,
    pub(super) scope: MaterialScope,
    /// Work orders with progress. They keep operation scope.
    pub(super) started: &'a BTreeSet<OrderRef>,
    /// Durable keys of ejected orders and transfers.
    pub(super) ejected: &'a BTreeMap<Supply, String>,
}

/// Dependencies and messages that come from the rows.
#[derive(Debug, Default)]
pub(super) struct Links {
    pub(super) edges: BTreeSet<(NodeKey, NodeKey)>,
    /// Steps that use the goods of each transfer.
    pub(super) users: BTreeMap<TransferRef, BTreeSet<OpKey>>,
    pub(super) ejected_supplies: BTreeMap<NodeKey, BTreeSet<String>>,
    pub(super) unavailable_parts: BTreeMap<NodeKey, BTreeSet<String>>,
    pub(super) lots: BTreeMap<OpKey, BTreeSet<Lot>>,
    pub(super) warnings: Vec<String>,
}

/// What one supply means for the node that waits for it.
struct Limit<'a> {
    unavailable: bool,
    part: Option<&'a String>,
    rejected: Option<&'a String>,
    supplier: Option<&'a NodeKey>,
    ready_at: Option<SchedTime>,
}

impl Links {
    fn apply(&mut self, node: &NodeKey, status: &mut MaterialStatus, limit: &Limit<'_>) {
        if limit.unavailable || limit.rejected.is_some() {
            *status = MaterialStatus::UnknownBlocked;
        }
        if limit.unavailable
            && let Some(part) = limit.part
        {
            let parts = self.unavailable_parts.entry(node.clone()).or_default();
            parts.insert(part.clone());
        }
        if let Some(name) = limit.rejected {
            let names = self.ejected_supplies.entry(node.clone()).or_default();
            names.insert(name.clone());
        } else if let Some(supplier) = limit.supplier {
            self.edges.insert((supplier.clone(), node.clone()));
        } else if let Some(ready) = limit.ready_at {
            *status = match *status {
                MaterialStatus::NotRequired => MaterialStatus::ReadyAt(ready),
                MaterialStatus::ReadyAt(old) => MaterialStatus::ReadyAt(old.max(ready)),
                MaterialStatus::UnknownBlocked => MaterialStatus::UnknownBlocked,
            };
        }
    }
}

/// Sets the material status of every consumer and returns the dependencies.
///
/// This step needs no database, so a caller can pass rows from memory. Skip a row
/// whose consumer is not in the snapshot.
pub(super) fn resolve(
    snapshot: &mut SchedulingSnapshot,
    rows: impl IntoIterator<Item = MaterialRow>,
    context: &Context<'_>,
) -> Links {
    let mut steps = BTreeMap::new();
    let mut last = BTreeMap::new();
    for order in &mut snapshot.orders {
        if let Some(op) = order.operations.last() {
            last.insert(order.order_ref.clone(), op.op_id.clone());
            steps.insert(order.order_ref.clone(), &mut order.operations);
        }
    }
    let mut trips: BTreeMap<_, _> = snapshot
        .transfers
        .iter_mut()
        .map(|t| {
            (
                t.transfer_ref.clone(),
                (&t.durable_key, &mut t.material_status),
            )
        })
        .collect();
    let material = snapshot.config.material_mode == MaterialConstraintMode::On;
    let run = context.mrp_run_id;
    let mut links = Links::default();
    let mut warned = BTreeSet::new();
    for row in rows {
        let rejected = context.ejected.get(&row.supply);
        let supplier = match &row.supply {
            Supply::Order(id) => last.get(id).map(|op| {
                NodeKey::from(OpKey {
                    order_ref: id.clone(),
                    op_id: op.clone(),
                })
            }),
            Supply::Transfer(id) => trips.contains_key(id).then(|| id.clone().into()),
            Supply::Inventory | Supply::External => None,
        };
        // A scheduled supplier determines readiness even for an uncertain peg.
        // Only on-hand stock can be ready without a date or a supplying operation.
        let external = rejected.is_none() && supplier.is_none();
        let mut limit = Limit {
            unavailable: row.growth.is_some()
                || row.has_unassigned != Some(false)
                || (external
                    && (row.uncertain
                        || (row.ready_at.is_none() && row.supply != Supply::Inventory))),
            part: None,
            rejected,
            supplier: supplier.as_ref(),
            ready_at: row.ready_at.filter(|_| !row.uncertain),
        };
        let (owner, operation) = match row.consumer {
            Consumer::Order(owner, operation) => (owner, operation),
            Consumer::Transfer(id) => {
                let Some((name, status)) = trips.get_mut(&id) else {
                    continue;
                };
                let node = NodeKey::from(id);
                if (row.growth.is_some() || row.has_unassigned.is_none())
                    && warned.insert((node.clone(), row.line))
                {
                    links.warnings.push(match &row.growth {
                        Some((remaining, required)) => format!(
                            "Transfer {name} has {remaining} base units to dispatch. MRP run {run} required {required}. MRP must run again."
                        ),
                        None => format!("The dispatch of transfer {name} is missing from MRP run {run}."),
                    });
                }
                links.apply(&node, status, &limit);
                continue;
            }
        };
        let Some(ops) = steps.get_mut(&owner) else {
            continue;
        };
        let operation_index = |id: ExtKey| ops.iter().position(|op| op.op_id == id).unwrap_or(0);
        let index = operation.map_or(0, operation_index);
        let op_key = |target: usize| OpKey {
            order_ref: owner.clone(),
            op_id: ops[target].op_id.clone(),
        };
        if material && let Some(lot) = row.lot {
            let consumer = row.lot_operation.map_or(index, operation_index);
            links.lots.entry(op_key(consumer)).or_default().insert(lot);
        }
        let name = &ops[index].durable_key;
        let line = &row.line;
        if (row.growth.is_some() || row.has_unassigned.is_none())
            && warned.insert((op_key(index).into(), line.clone()))
        {
            links.warnings.push(match &row.growth {
                Some((remaining, required)) => format!(
                    "Input {line} of operation {name} has {remaining} base units remaining. MRP run {run} required {required}. MRP must run again."
                ),
                None => format!("Input {line} of operation {name} is missing from MRP run {run}."),
            });
        }
        if let (Supply::Transfer(id), Some(_)) = (&row.supply, &supplier) {
            let users = links.users.entry(id.clone()).or_default();
            users.insert(op_key(index));
        }

        // Only readiness and supply dependencies apply twice. The input,
        // its warnings and its lot still belong to the consuming operation.
        let upfront = context.scope == MaterialScope::Order && !context.started.contains(&owner);
        limit.part = row.part.as_ref().filter(|_| upfront);
        let first = (upfront && index != 0).then_some(0);
        for target in std::iter::once(index).chain(first) {
            let op = &mut ops[target];
            let node = NodeKey::from(OpKey {
                order_ref: owner.clone(),
                op_id: op.op_id.clone(),
            });
            links.apply(&node, &mut op.material_status, &limit);
        }
    }
    links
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

impl Input {
    fn row(self, clock: Clock, transfers: &BTreeSet<TransferRef>) -> Result<MaterialRow, Error> {
        let consumer = match self.order_type.as_str() {
            "planned_transfer" => Consumer::Transfer(TransferRef::PlannedOrder(key(self.order_id))),
            "firm_planned_transfer" => {
                Consumer::Transfer(TransferRef::FirmPlannedOrder(key(self.order_id)))
            }
            "transfer" => Consumer::Transfer(TransferRef::TransferOrderLine(key(self.order_id))),
            order_type => Consumer::Order(
                order_ref(order_type, self.order_id)
                    .ok_or_else(|| error::unknown("material order type", order_type))?,
                self.operation_id.map(key),
            ),
        };
        let supply = match (self.supply_type.as_deref(), self.supply_id) {
            (Some("inventory"), _) => Supply::Inventory,
            (Some("transfer_order" | "transfer_awaiting_dispatch"), Some(id)) => {
                Supply::Transfer(TransferRef::TransferOrderLine(key(id)))
            }
            (Some(order_type), Some(id)) => {
                // A planned or firm planned order can be a transfer.
                let transfer = match order_type {
                    "planned_order" => Some(TransferRef::PlannedOrder(key(id))),
                    "firm_planned_order" => Some(TransferRef::FirmPlannedOrder(key(id))),
                    _ => None,
                };
                match transfer.filter(|t| transfers.contains(t)) {
                    Some(transfer) => Supply::Transfer(transfer),
                    None => order_ref(order_type, id).map_or(Supply::External, Supply::Order),
                }
            }
            _ => Supply::External,
        };
        Ok(MaterialRow {
            consumer,
            line: self.line,
            part: self.part,
            growth: self.growth,
            lot: self.lot.map(|(id, item, expiration_at)| Lot {
                id,
                item,
                expiration_at,
            }),
            lot_operation: self.lot_operation_id.map(key),
            has_unassigned: self.has_unassigned,
            supply,
            uncertain: self.uncertain,
            ready_at: self.ready_at.map(|at| clock.to_sched(at)).transpose()?,
        })
    }
}

pub(super) async fn load(
    db: &mut PgConnection,
    clock: Clock,
    mrp_run_id: Uuid,
    scope: MaterialScope,
    fail_fast: bool,
    data: &mut Extracted,
) -> Result<(), Error> {
    let mut consumers = Consumers::default();
    for order in &data.snapshot.orders {
        if matches!(order.order_ref, OrderRef::WorkOrder(_)) {
            for op in &order.operations {
                consumers.work_steps.push(uuid(&op.op_id)?);
            }
        }
    }
    for transfer in &data.snapshot.transfers {
        let (ids, id) = match &transfer.transfer_ref {
            TransferRef::PlannedOrder(id) => (&mut consumers.planned_transfers, id),
            TransferRef::FirmPlannedOrder(id) => (&mut consumers.firm_planned_transfers, id),
            TransferRef::TransferOrderLine(id) => (&mut consumers.transfer_lines, id),
        };
        ids.push(uuid(id)?);
    }
    let started = if scope == MaterialScope::Order && !consumers.work_steps.is_empty() {
        started_orders(db, clock, &consumers.work_steps)
            .await?
            .into_iter()
            .map(|id| OrderRef::WorkOrder(key(id)))
            .collect()
    } else {
        BTreeSet::new()
    };
    let orders = data.ejected_orders.iter().map(|e| {
        let supply = Supply::Order(e.order.order_ref.clone());
        (supply, e.order.durable_key.clone())
    });
    let transfers = data.ejected_transfers.iter().map(|e| {
        let supply = Supply::Transfer(e.transfer.transfer_ref.clone());
        (supply, e.transfer.durable_key.clone())
    });
    let ejected = orders.chain(transfers).collect();
    let ejected_transfers = data.ejected_transfers.iter().map(|e| &e.transfer);
    let known = data
        .snapshot
        .transfers
        .iter()
        .chain(ejected_transfers)
        .map(|t| t.transfer_ref.clone())
        .collect();
    let rows = inputs(db, mrp_run_id, &data.planning_timezone, &consumers, scope)
        .await?
        .into_iter()
        .map(|input| input.row(clock, &known))
        .collect::<Result<Vec<_>, _>>()?;
    let context = Context {
        mrp_run_id,
        scope,
        started: &started,
        ejected: &ejected,
    };
    let mut links = resolve(&mut data.snapshot, rows, &context);
    let cyclic = cycles::find(&data.snapshot, &links.edges);
    if fail_fast && let Some((name, fault)) = cyclic.first_key_value() {
        return Err(error::invalid_transfer(name, fault));
    }
    let transfers = cycles::eject(&mut data.snapshot, &mut links, &cyclic);
    data.ejected_transfers.extend(transfers);
    data.ejected_supplies = links.ejected_supplies;
    data.unavailable_parts = links.unavailable_parts;
    data.lots = links.lots;
    data.warnings.append(&mut links.warnings);

    let suppliers = links.edges.iter().map(|(supplier, _)| supplier).collect();
    let lags = lags(db, &data.snapshot, &suppliers).await?;
    for (predecessor, successor) in links.edges {
        data.snapshot.precedence_edges.push(PrecedenceEdge {
            lag: lags[&predecessor].clone(),
            predecessor,
            successor,
        });
    }
    for (node, lag) in lags {
        if let NodeKey::Transfer(id) = node {
            let users = links.users.remove(&id).unwrap_or_default();
            data.receipts.insert(id, Receipt { lag, users });
        }
    }
    Ok(())
}

/// Count working days after the first open day on or after receipt.
///
/// Return the goods processing of each supplying order and of every transfer.
async fn lags(
    db: &mut PgConnection,
    snapshot: &SchedulingSnapshot,
    suppliers: &BTreeSet<&NodeKey>,
) -> Result<BTreeMap<NodeKey, EdgeLag>, Error> {
    let mut items = Vec::new();
    let mut sites = Vec::new();
    let mut firm_planned_orders = Vec::new();
    let mut nodes = Vec::new();
    for order in &snapshot.orders {
        let Some(op) = order.operations.last() else {
            continue;
        };
        let node = NodeKey::from(OpKey {
            order_ref: order.order_ref.clone(),
            op_id: op.op_id.clone(),
        });
        if suppliers.contains(&node) {
            items.push(uuid(&order.item_id)?);
            sites.push(uuid(&order.site_location_id)?);
            firm_planned_orders.push(match &order.order_ref {
                OrderRef::FirmPlannedOrder(id) => Some(uuid(id)?),
                _ => None,
            });
            nodes.push(node);
        }
    }
    for transfer in &snapshot.transfers {
        items.push(uuid(&transfer.item_id)?);
        sites.push(uuid(&transfer.dst_site_location_id)?);
        firm_planned_orders.push(match &transfer.transfer_ref {
            TransferRef::FirmPlannedOrder(id) => Some(uuid(id)?),
            _ => None,
        });
        nodes.push(transfer.transfer_ref.clone().into());
    }
    if nodes.is_empty() {
        return Ok(BTreeMap::new());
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
    for (node, row) in nodes.into_iter().zip(rows) {
        let site = row.try_get("number")?;
        if row.try_get::<Option<Uuid>, _>("calendar_id")?.is_none() {
            return Err(error::missing_calendar("site", site));
        }
        let days: i64 = row.try_get("days")?;
        result.insert(
            node,
            EdgeLag::WorkingDays {
                site_day_table_id: key(row.try_get("site")?),
                days: u32::try_from(days).map_err(|_| error::quantity(site))?,
            },
        );
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use sched_core::fixture::{SnapshotBuilder, op_key, operation};
    use sched_core::{
        Direction, ExtKey, MaterialConstraintMode, MaterialStatus, NodeKey, OrderRef,
        ResourceSelector, RunDuration, SchedOperation, SchedTime, TransferRef,
    };
    use uuid::Uuid;

    use super::{Consumer, Context, MaterialRow, Supply, resolve};
    use crate::MaterialScope;

    fn step(name: &str, line_number: i32) -> SchedOperation {
        let machine = ResourceSelector::Specific(ExtKey("machine".into()));
        operation(name, line_number, machine, RunDuration::FixedSeconds(60))
    }

    fn row(consumer: Consumer, supply: Supply, ready_at: Option<i64>) -> MaterialRow {
        MaterialRow {
            consumer,
            line: String::new(),
            part: None,
            growth: None,
            lot: None,
            lot_operation: None,
            has_unassigned: Some(false),
            supply,
            uncertain: false,
            ready_at: ready_at.map(SchedTime),
        }
    }

    #[test]
    fn rows_from_memory_link_production_transfers_and_assembly() {
        let mut b = SnapshotBuilder::default();
        b.config(Direction::Forward, MaterialConstraintMode::On, 1000);
        let made = b.order("made", 900, [step("cut", 1), step("weld", 2)]);
        let whole = b.order("whole", 900, [step("prepare", 1), step("join", 2)]);
        let sites = ["west", "hub", "east"].map(|name| ExtKey(name.into()));
        let first = b.transfer("first", [&sites[0], &sites[1]], 0, 1, 900);
        let second = b.transfer("second", [&sites[1], &sites[2]], 0, 1, 900);
        let lost = b.transfer("lost", [&sites[0], &sites[2]], 0, 1, 900);
        let mut snapshot = b.build();

        let rejected = TransferRef::TransferOrderLine(ExtKey("rejected".into()));
        let outside = TransferRef::PlannedOrder(ExtKey("outside".into()));
        let join = || Consumer::Order(whole.clone(), Some(ExtKey("join".into())));
        let dispatch = |id: &TransferRef| Consumer::Transfer(id.clone());
        let mut missing = row(dispatch(&lost), Supply::External, None);
        missing.has_unassigned = None;
        let mut uncertain = row(join(), Supply::Transfer(second.clone()), Some(900));
        uncertain.uncertain = true;
        let rows = [
            row(dispatch(&first), Supply::Order(made.clone()), Some(700)),
            row(dispatch(&first), Supply::External, Some(300)),
            row(
                dispatch(&second),
                Supply::Transfer(first.clone()),
                Some(800),
            ),
            row(dispatch(&second), Supply::Inventory, None),
            uncertain,
            // A transfer outside the schedule counts with its date.
            row(join(), Supply::Transfer(outside.clone()), Some(400)),
            missing,
            row(dispatch(&lost), Supply::Transfer(rejected.clone()), None),
            row(Consumer::Transfer(outside), Supply::Inventory, None),
        ];
        let ejected = BTreeMap::from([(Supply::Transfer(rejected), "transfer:bad".to_owned())]);
        let started = BTreeSet::<OrderRef>::new();
        let context = Context {
            mrp_run_id: Uuid::nil(),
            scope: MaterialScope::Order,
            started: &started,
            ejected: &ejected,
        };
        let links = resolve(&mut snapshot, rows, &context);

        let node = |id: &TransferRef| NodeKey::from(id.clone());
        assert_eq!(
            links.edges,
            BTreeSet::from([
                (op_key(&made, "weld").into(), node(&first)),
                (node(&first), node(&second)),
                (node(&second), op_key(&whole, "prepare").into()),
                (node(&second), op_key(&whole, "join").into()),
            ])
        );
        // Only the consuming step uses the goods.
        assert_eq!(
            links.users,
            BTreeMap::from([(second, BTreeSet::from([op_key(&whole, "join")]))])
        );
        assert_eq!(
            links.ejected_supplies,
            BTreeMap::from([(node(&lost), BTreeSet::from(["transfer:bad".to_owned()]))])
        );
        assert_eq!(
            links.warnings,
            [format!(
                "The dispatch of transfer lost is missing from MRP run {}.",
                Uuid::nil()
            )]
        );
        let status: Vec<_> = snapshot
            .transfers
            .iter()
            .map(|t| t.material_status)
            .chain(
                snapshot.orders[1]
                    .operations
                    .iter()
                    .map(|op| op.material_status),
            )
            .collect();
        assert_eq!(
            status,
            [
                MaterialStatus::ReadyAt(SchedTime(300)),
                MaterialStatus::NotRequired,
                MaterialStatus::UnknownBlocked,
                MaterialStatus::ReadyAt(SchedTime(400)),
                MaterialStatus::ReadyAt(SchedTime(400)),
            ]
        );
    }
}

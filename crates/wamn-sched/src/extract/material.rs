//! External material readiness and dependencies on scheduled supplies.

mod shared;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use sched_core::{
    CapacityMode, EdgeLag, NodeKey, OpKey, OrderRef, SchedulingSnapshot, TransferRef,
    material::{
        Consumer, LotUse, MaterialContext, MaterialIssue, MaterialRow, PartItem, Supply, add_edges,
        resolve,
    },
};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::{Clock, Extracted, MaterialScope, Receipt, cycles, sales};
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
    part_id: Option<Uuid>,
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

/// SQL for the present type of the supply `u`, after firming and conversion to `c`.
macro_rules! supply_type {
    () => {
        "CASE WHEN c.status = 'converted' THEN c.order_type || '_order'
              WHEN c.id IS NOT NULL THEN 'firm_planned_order'
              ELSE u.supply_type END"
    };
}

/// SQL for the identifier that belongs to [supply_type].
macro_rules! supply_id {
    () => {
        "coalesce(c.converted_work_order_id, c.converted_purchase_order_id,
                  (SELECT l.id FROM transfer_order_line l
                   WHERE l.transfer_order_id = c.converted_transfer_order_id AND l.line_number = 1
                     AND l.item_id = c.item_id AND l.demand_pool_id = c.demand_pool_id),
                  c.converted_transfer_order_id, c.id, u.work_order_id, u.planned_order_id, u.purchase_order_line_id,
                  u.purchase_order_line_release_id, u.transfer_order_line_id)"
    };
}

/// SQL that finds the firm planned order `c` of the supply `u`.
macro_rules! firm_supply {
    () => {
        "LEFT JOIN mrp_firm_planned_order c
              ON c.id = u.firm_planned_order_id
              OR (c.origin_run_id = u.mrp_run_id AND c.origin_planned_order_id = u.planned_order_id)"
    };
}
pub(super) use {firm_supply, supply_id, supply_type};

/// Number leaves as in `wamn_mrp::firm::freeze_lines`. Conversion keeps
/// those line numbers even when a component falls back to the first step.
async fn inputs(
    db: &mut PgConnection,
    run: Uuid,
    timezone: &str,
    consumers: &Consumers,
) -> Result<Vec<Input>, sqlx::Error> {
    sqlx::query_as(concat!(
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
         ), ",include_str!("material/operations.sql"),", components AS (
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
             JOIN work_order w ON w.id = o.work_order_id
             JOIN work_order_operation_line_type t ON t.id = l.type_id
             JOIN work_order_operation_line_status s ON s.id = l.status_id
             LEFT JOIN item i ON i.id = l.item_id
             LEFT JOIN unit_of_measure u ON u.id = l.uom_id AND u.uom_type_id = i.uom_type_id
             CROSS JOIN LATERAL (
                 -- OFFSET 0 keeps one result for each row. Without it, PostgreSQL calls open_part_need
                 -- for each line or repeats this sum. Most orders have no scrap.
                 SELECT CASE WHEN w.scrapped_quantity > 0 THEN (
                            SELECT coalesce(sum(b.scrapped_quantity), 0) FROM work_order_operation b
                            WHERE b.work_order_id = w.id AND b.line_number < o.line_number)
                        ELSE 0 END AS scrapped_before OFFSET 0
             ) lost
             CROSS JOIN LATERAL (SELECT l.expected_quantity * (1 + l.scrap_allowance_rate) AS gross) g
             LEFT JOIN unit_of_measure_type y ON y.id = u.uom_type_id
             CROSS JOIN LATERAL (
                 -- MRP reads the same need, also after a loss at an earlier operation.
                 SELECT open_part_need(l.expected_quantity, l.quantity_per_unit, l.scrap_allowance_rate,
                                       l.consumed_quantity, u.conversion_rate, y.whole_units, w.start_qty,
                                       lost.scrapped_before) AS remaining
             ) q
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
                    OR open_need(g.gross * u.conversion_rate, y.whole_units) = 0)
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
             FROM unnest($4::uuid[]) t(id)
             LEFT JOIN needs r ON r.demand_planned_order_id = t.id AND r.parent_requirement_id IS NULL
             LEFT JOIN planned p ON p.demand_planned_order_id = t.id
             UNION ALL
             SELECT 'firm_planned_transfer', t.id, NULL::uuid, '', c.item_id, c.need_id, NULL::record
             FROM unnest($5::uuid[]) t(id) LEFT JOIN components c ON c.id = t.id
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
             WHERE l.id = ANY($6)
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
               AND delivery.date >= ", wamn_mrp::planning_date_sql!("run.snapshot_at", "$2::text"), "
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
         SELECT i.*, part.id AS part_id, part.number AS part, op.bom_operation_id AS lot_operation_id,
                CASE WHEN lot.expiration_at < 'infinity' THEN ROW(lot.id, item.number::text, lot.expiration_at::text) END AS lot,
                r.required_qty > coalesce(r.assigned_qty, 0) AS has_unassigned,
                CASE WHEN way.id IS NOT NULL THEN 'transfer_in_transit' ELSE ",
        supply_type!(),
        " END AS supply_type,
                ",
        supply_id!(),
        " AS supply_id,
                way.id IS NULL AND (p.supply_uncertain OR c.status = 'cancelled' OR EXISTS (
                    -- A work order that closed before it built the pegged units brings no more.
                    SELECT FROM work_order made
                    JOIN work_order_status ws ON ws.id = made.status_id
                    JOIN unit_of_measure mu ON mu.id = made.uom_id
                    WHERE made.id = coalesce(c.converted_work_order_id, u.work_order_id) AND NOT ws.open
                      AND made.built_quantity * mu.conversion_rate < (
                          SELECT sum(g.pegged_qty) FROM mrp_pegging g
                          WHERE g.mrp_run_id = u.mrp_run_id AND g.supply_id = u.id)
                )) IS TRUE AS uncertain,
                CASE WHEN s.receiving_cutoff_time = time '24:00'
                     THEN ", wamn_mrp::day_start_sql!("coalesce(way.available_date, p.effective_avail_date) + 1", "$2"), "
                     WHEN coalesce(s.receiving_cutoff_time, time '00:00') = time '00:00'
                     THEN ", wamn_mrp::day_start_sql!("coalesce(way.available_date, p.effective_avail_date)", "$2"), "
                     ELSE (coalesce(way.available_date, p.effective_avail_date) + s.receiving_cutoff_time)
                         AT TIME ZONE $2::text END AS ready_at
         FROM inputs i LEFT JOIN leaves r ON r.id = i.need_id
         LEFT JOIN item part ON part.id = coalesce(r.item_id, i.item_id)
         LEFT JOIN planned_operations op ON i.order_type = 'planned_order' AND op.id = i.need_id
         LEFT JOIN mrp_pegging p ON p.mrp_run_id = $1 AND p.requirement_id = r.id
         LEFT JOIN on_the_way way ON way.id = p.id
         LEFT JOIN mrp_supply u ON u.mrp_run_id = p.mrp_run_id AND u.id = p.supply_id
         LEFT JOIN inventory inv ON inv.id = u.inventory_id
         LEFT JOIN lot ON lot.id = coalesce(u.lot_id, inv.lot_id)
         LEFT JOIN item ON item.id = lot.item_id
         ",
        firm_supply!(),
        "
         LEFT JOIN sched_site_policy s ON s.site_location_id = r.site_location_id
         -- Even an empty phantom can grow after MRP.
         WHERE i.need_id IS NULL OR r.id IS NOT NULL OR i.growth IS NOT NULL
         ORDER BY i.order_type, i.order_id, i.operation_id, i.line, i.need_id, p.id"
    ))
    .bind(run)
    .bind(timezone)
    .bind(&consumers.work_steps)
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

// Read the full route. A finished or running step can be absent from the snapshot.
async fn started_orders(
    db: &mut PgConnection,
    clock: Clock,
    work_steps: &[Uuid],
) -> sqlx::Result<BTreeSet<Uuid>> {
    let ids = sqlx::query_scalar(concat!(
        "SELECT w.id FROM work_order w
         WHERE w.id IN (SELECT work_order_id FROM work_order_operation WHERE id = ANY($2))
           AND ",
        include_str!("started.sql")
    ))
    .bind(clock.snapshot_at)
    .bind(work_steps)
    .fetch_all(db)
    .await?;
    Ok(ids.into_iter().collect())
}

/// Returns the supply with a type and identifier of [supply_type] and [supply_id].
///
/// Give the transfers of this schedule, also the ejected ones.
pub(super) fn supply(
    supply_type: Option<&str>,
    id: Option<Uuid>,
    transfers: &BTreeSet<TransferRef>,
) -> Supply {
    match (supply_type, id) {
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
    }
}

impl Input {
    fn row(
        self,
        clock: Clock,
        transfers: &BTreeSet<TransferRef>,
        items: &mut BTreeMap<Uuid, Arc<PartItem>>,
    ) -> Result<MaterialRow, Error> {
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
        // All rows of one item share its number.
        let item = self.part_id.zip(self.part).map(|(id, number)| {
            let item = items.entry(id);
            let item = item.or_insert_with(|| {
                Arc::new(PartItem {
                    number,
                    id: key(id),
                })
            });
            item.clone()
        });
        Ok(MaterialRow {
            consumer,
            line: self.line,
            item,
            growth: self.growth,
            lot: self.lot.map(|(id, item, expiration_at)| LotUse {
                id,
                item,
                expiration_at,
            }),
            lot_operation: self.lot_operation_id.map(key),
            has_unassigned: self.has_unassigned,
            supply: supply(self.supply_type.as_deref(), self.supply_id, transfers),
            uncertain: self.uncertain,
            ready_at: self.ready_at.map(|at| clock.to_sched(at)).transpose()?,
        })
    }
}

pub(super) async fn load(
    db: &mut PgConnection,
    clock: Clock,
    mrp_run_id: Uuid,
    options: &super::ExtractOptions,
    data: &mut Extracted,
) -> Result<(), Error> {
    let scope = options.material_scope;
    let fail_fast = options.fail_fast;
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
    let ejected: BTreeMap<_, _> = orders.chain(transfers).collect();
    let ejected_transfers = data.ejected_transfers.iter().map(|e| &e.transfer);
    let known: BTreeSet<_> = data
        .snapshot
        .transfers
        .iter()
        .chain(ejected_transfers)
        .map(|t| t.transfer_ref.clone())
        .collect();
    let context = MaterialContext {
        scope,
        started: &started,
        ejected: &ejected,
    };
    let shared = match options.supply_links {
        Some(rule) => rule == sched_core::shared::SupplyLinks::Shared,
        None => {
            sqlx::query_scalar::<_, bool>(
                "SELECT supply_links='shared' FROM system_setting WHERE singleton_key",
            )
            .fetch_one(&mut *db)
            .await?
        }
    };
    let rows = if shared
        && data.snapshot.config.capacity_mode == CapacityMode::Finite
        && options.material_mode == sched_core::MaterialConstraintMode::On
    {
        shared::load(db, clock, mrp_run_id, data, &context, &known).await?
    } else {
        if data.snapshot.config.capacity_mode == CapacityMode::Finite {
            data.sales =
                sales::load(db, clock, mrp_run_id, &data.planning_timezone, &known).await?;
        }
        let mut items = BTreeMap::new();
        inputs(db, mrp_run_id, &data.planning_timezone, &consumers)
            .await?
            .into_iter()
            .map(|input| input.row(clock, &known, &mut items))
            .collect::<Result<Vec<_>, _>>()?
    };
    warn_missing_operations(db, mrp_run_id, data).await?;
    let mut links = resolve(&mut data.snapshot, rows, &context);
    let cyclic = cycles::find(&data.snapshot, &links.edges);
    if fail_fast && let Some((name, fault)) = cyclic.first_key_value() {
        return Err(error::invalid_transfer(name, fault));
    }
    let transfers = cycles::eject(&mut data.snapshot, &mut links, &cyclic);
    data.ejected_transfers.extend(transfers);
    data.ejected_supplies = links.ejected_supplies;
    data.unavailable_parts = links.unavailable_parts;
    data.parts = links.parts;
    data.lots = links.lots;
    data.warnings
        .extend(links.issues.iter().map(|issue| warning(issue, mrp_run_id)));

    let suppliers = links.edges.iter().map(|(supplier, _)| supplier).collect();
    let lags = lags(db, &data.snapshot, &suppliers).await?;
    add_edges(&mut data.snapshot, links.edges, |supplier| {
        lags[supplier].clone()
    });
    for (node, lag) in lags {
        if let NodeKey::Transfer(id) = node {
            let users = links.users.remove(&id).unwrap_or_default();
            data.receipts.insert(id, Receipt { lag, users });
        }
    }
    Ok(())
}

fn warning(issue: &MaterialIssue, run: Uuid) -> String {
    match issue {
        MaterialIssue::Growth {
            node,
            name,
            line,
            remaining,
            required,
        } => match node {
            NodeKey::Operation(_) => format!(
                "Input {line} of operation {name} has {remaining} base units remaining. MRP run {run} required {required}. MRP must run again."
            ),
            NodeKey::Transfer(_) => format!(
                "Transfer {name} has {remaining} base units to dispatch. MRP run {run} required {required}. MRP must run again."
            ),
        },
        MaterialIssue::Missing { node, name, line } => match node {
            NodeKey::Operation(_) => {
                format!("Input {line} of operation {name} is missing from MRP run {run}.")
            }
            NodeKey::Transfer(_) => {
                format!("The dispatch of transfer {name} is missing from MRP run {run}.")
            }
        },
    }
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

// Both supply modes fall back to the first step of an advisory order. Work order
// lines belong to real operations, including finished steps outside the snapshot.
async fn warn_missing_operations(
    db: &mut PgConnection,
    run: Uuid,
    data: &mut Extracted,
) -> Result<(), Error> {
    let orders: BTreeMap<_, _> = data
        .snapshot
        .orders
        .iter()
        .map(|o| (&o.order_ref, o.durable_key.as_str()))
        .collect();
    let rows = sqlx::query(
        "WITH parts AS (
            SELECT false AS firm, p.id, p.bom_revision_id, r.bom_operation_line_id, r.item_id
            FROM mrp_requirement r JOIN mrp_planned_order p
              ON p.mrp_run_id=r.mrp_run_id AND p.id=r.demand_planned_order_id
            WHERE r.mrp_run_id=$1 AND r.bom_operation_line_id IS NOT NULL
              -- The kit operation owns all phantom children, as in material/operations.sql.
              AND r.parent_requirement_id IS NULL
            UNION ALL
            SELECT true, f.id, f.bom_revision_id, l.bom_operation_line_id, l.item_id
            FROM mrp_firm_planned_order f JOIN mrp_firm_planned_order_line l ON l.firm_planned_order_id=f.id
            WHERE f.status='firmed' AND l.bom_operation_line_id IS NOT NULL
        )
        SELECT p.firm,p.id,i.number AS item,l.number AS line,o.number AS operation,o.line_number
        FROM parts p LEFT JOIN bom_operation_line l ON l.id=p.bom_operation_line_id
        JOIN item i ON i.id=p.item_id
        LEFT JOIN bom_operation o ON o.id=l.bom_operation_id
        LEFT JOIN bom_operation_status s ON s.id=o.status_id
        WHERE s.code IS DISTINCT FROM 'active' OR o.bom_revision_id IS DISTINCT FROM p.bom_revision_id
        ORDER BY p.firm,p.id,o.line_number,l.number,i.number")
        .bind(run).fetch_all(db).await?;
    for row in rows {
        let id = key(row.try_get("id")?);
        let owner = if row.try_get("firm")? {
            OrderRef::FirmPlannedOrder(id)
        } else {
            OrderRef::PlannedOrder(id)
        };
        if let Some(order) = orders.get(&owner) {
            let item: &str = row.try_get("item")?;
            let Some(line) = row.try_get::<Option<&str>, _>("line")? else {
                data.warnings.push(format!("Order {order}, part {item} has a missing BOM line. The part is planned at the first step."));
                continue;
            };
            let operation: &str = row.try_get("operation")?;
            let number: i32 = row.try_get("line_number")?;
            data.warnings.push(format!("Order {order}, line {line} for part {item} names unknown or inactive operation {operation} ({number}). The part is planned at the first step."));
        }
    }
    Ok(())
}

//! Read the ledger directly so planned order IDs can be passed to `firm`.

use anyhow::{Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use sqlx::{PgPool, Row, postgres::PgRow};
use uuid::Uuid;

fn format_snapshot(instant: DateTime<Utc>) -> String {
    instant.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

pub(super) fn origin(run: Uuid, snapshot_at: Option<DateTime<Utc>>) {
    let instant = snapshot_at.map_or_else(|| "unavailable".to_owned(), format_snapshot);
    println!("Origin run {run}  snapshot at {instant}");
}

pub(super) async fn firm_planned_order(pool: &PgPool, id: Uuid) -> Result<()> {
    let (status, run, snapshot_at): (String, Uuid, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT c.status, c.origin_run_id, r.snapshot_at
         FROM mrp_firm_planned_order c LEFT JOIN mrp_run r ON r.id = c.origin_run_id
         WHERE c.id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .with_context(|| format!("Unknown firm planned order {id}"))?;
    println!("Firm planned order {id}  status {status}");
    origin(run, snapshot_at);
    Ok(())
}

pub(super) async fn display(pool: &PgPool, requested: Option<Uuid>) -> Result<()> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    let (run, snapshot_at, status, simulation, timezone): (
        Uuid,
        DateTime<Utc>,
        String,
        bool,
        String,
    ) = sqlx::query_as(
        "SELECT r.id, r.snapshot_at, r.status, r.simulation, s.timezone
         FROM mrp_run r CROSS JOIN mrp_planning_control c
         JOIN system_setting s USING (singleton_key)
         WHERE c.singleton_key AND r.id = coalesce($1, c.authoritative_run_id)",
    )
    .bind(requested)
    .fetch_optional(&mut *tx)
    .await?
    .with_context(|| match requested {
        Some(id) => format!("Unknown run {id}"),
        None => "No authoritative run has been published".into(),
    })?;

    let planned_orders = sqlx::query(
        "SELECT p.id::text, i.number, concat_ws(' ', s.number, s.name), p.order_type,
                trim_scale(p.quantity)::text,
                CASE WHEN p.order_type = 'work' THEN trim_scale(p.start_qty)::text END, p.release_date::text, p.receipt_date::text,
                p.available_date::text, coalesce(p.projected_available_date::text, 'unknown')
         FROM mrp_planned_order p JOIN item i ON i.id = p.item_id
         JOIN location s ON s.id = p.site_location_id
         WHERE p.mrp_run_id = $1 ORDER BY p.release_date, i.number, s.number, p.split_index, p.id",
    )
    .bind(run)
    .fetch_all(&mut *tx)
    .await?;
    let requirements = sqlx::query(
        "WITH pegs AS (
             SELECT requirement_id, sum(pegged_qty) FILTER (WHERE supply_uncertain) AS uncertain,
                    string_agg(DISTINCT concat_ws(' ', u.supply_type, u.lot_id), ', '
                               ORDER BY concat_ws(' ', u.supply_type, u.lot_id)) AS supply
             FROM mrp_pegging g JOIN mrp_supply u ON u.mrp_run_id = g.mrp_run_id AND u.id = g.supply_id
             WHERE g.mrp_run_id = $1 GROUP BY requirement_id
         )
         SELECT r.id::text, CASE
                    WHEN r.demand_sales_order_line_id IS NOT NULL THEN 'sales_order_line'
                    WHEN r.demand_sales_order_line_release_id IS NOT NULL THEN 'sales_order_line_release'
                    WHEN r.demand_forecast_id IS NOT NULL THEN 'forecast'
                    WHEN r.demand_work_order_operation_line_id IS NOT NULL THEN 'work_order_operation_line'
                    WHEN r.demand_transfer_order_line_id IS NOT NULL THEN 'transfer_order_line'
                    WHEN r.demand_firm_planned_order_line_id IS NOT NULL THEN 'firm_planned_order_line'
                    ELSE 'planned_' || o.order_type || '_order'
                END,
                coalesce(r.demand_sales_order_line_id, r.demand_sales_order_line_release_id,
                         r.demand_forecast_id, r.demand_work_order_operation_line_id,
                         r.demand_transfer_order_line_id, r.demand_firm_planned_order_line_id,
                         r.demand_planned_order_id)::text, i.number,
                concat_ws(' ', s.number, s.name), d.number, r.need_date::text,
                trim_scale(r.required_qty)::text, trim_scale(r.covered_on_time_qty)::text,
                trim_scale(r.covered_late_qty)::text, trim_scale(coalesce(p.uncertain, 0))::text,
                trim_scale(r.uncovered_qty)::text, CASE WHEN r.at_risk THEN 'yes' ELSE 'no' END,
                coalesce(r.projected_coverage_date::text, 'unknown'), p.supply
         FROM mrp_requirement r JOIN item i ON i.id = r.item_id
         LEFT JOIN mrp_planned_order o ON o.mrp_run_id = r.mrp_run_id AND o.id = r.demand_planned_order_id
         JOIN demand_pool d ON d.id = r.demand_pool_id
         JOIN location s ON s.id = r.site_location_id LEFT JOIN pegs p ON p.requirement_id = r.id
         WHERE r.mrp_run_id = $1 ORDER BY r.need_date, i.number, s.number, r.id",
    )
    .bind(run)
    .fetch_all(&mut *tx)
    .await?;
    let actions = sqlx::query(
        "SELECT i.number, concat_ws(' ', s.number, s.name), a.action_type,
                CASE WHEN a.requirement_id IS NOT NULL THEN 'requirement'
                     ELSE coalesce(u.supply_type, 'item_site_pool') END,
                coalesce(u.lot_id, coalesce(a.requirement_id, u.purchase_order_line_id,
                         u.purchase_order_line_release_id, u.work_order_id, u.transfer_order_line_id,
                         u.firm_planned_order_id, u.planned_order_id)::text),
                a.scheduled_date::text, a.suggested_date::text,
                trim_scale(a.scheduled_qty)::text, trim_scale(a.suggested_qty)::text, a.reason
         FROM mrp_action_message a JOIN item i ON i.id = a.item_id
         JOIN location s ON s.id = a.site_location_id
         LEFT JOIN mrp_supply u ON u.mrp_run_id = a.mrp_run_id AND u.id = a.supply_id
         WHERE a.mrp_run_id = $1
         ORDER BY a.scheduled_date, i.number, s.number,
                  -- Preserve the original order for ties. Put cancel and decrease_qty just after
                  -- the excess message they replace so reschedule_out still comes first.
                  array_position(ARRAY[
                      'blocked_allocation', 'reschedule_out', 'dependency_cycle', 'engineering_hold',
                      'excess_within_horizon', 'cancel', 'decrease_qty',
                      'reschedule_in', 'late_component', 'past_due_release',
                      'review_displaced_receipt', 'expiring_stock', 'shortage'
                  ], a.action_type), a.id",
    )
    .bind(run)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let scope = if simulation { "  simulation" } else { "" };
    let instant = format_snapshot(snapshot_at);
    println!("Run {run}  snapshot at {instant}  status {status}{scope}");
    println!("Current planning timezone  {timezone}");
    table(
        "Planned orders",
        &[
            "ID",
            "Item",
            "Site",
            "Type",
            "Qty",
            "Start qty",
            "Release",
            "Receipt",
            "Available",
            "Projected",
        ],
        &planned_orders,
    )?;
    table(
        "Requirements",
        &[
            "Requirement ID",
            "Demand type",
            "Demand ID",
            "Item",
            "Site",
            "Demand pool",
            "Need",
            "Qty",
            "On-time",
            "Late",
            "Uncertain",
            "Uncovered",
            "At risk",
            "Projected coverage",
            "Pegged supply",
        ],
        &requirements,
    )?;
    println!("Uncovered includes uncertain supply.");
    table(
        "Actions",
        &[
            "Item",
            "Site",
            "Action type",
            "Target",
            "Target ID",
            "Scheduled",
            "Suggested",
            "Qty",
            "New qty",
            "Reason",
        ],
        &actions,
    )?;
    Ok(())
}

// Each query returns text columns, using NULL for inapplicable values.
fn table(title: &str, headers: &[&str], rows: &[PgRow]) -> Result<()> {
    let mut widths: Vec<_> = headers.iter().map(|h| h.len()).collect();
    let mut lines = vec![headers.to_vec()];
    for row in rows {
        let mut line = Vec::new();
        for (i, width) in widths.iter_mut().enumerate() {
            let value = row.try_get::<Option<&str>, _>(i)?.unwrap_or("-");
            *width = (*width).max(value.chars().count());
            line.push(value);
        }
        lines.push(line);
    }
    println!("\n{title} ({})", rows.len());
    // Leave the last cell unpadded so the stored action reason prints verbatim.
    if let Some(last) = widths.last_mut() {
        *last = 0;
    }
    for line in lines {
        let cells: Vec<_> = line
            .iter()
            .zip(&widths)
            .map(|(value, width)| format!("{value:<width$}"))
            .collect();
        println!("{}", cells.join("  "));
    }
    Ok(())
}

use std::fmt::Write;

use sqlx::PgPool;
use uuid::Uuid;

use super::{Case, CheckResult, Report};
use crate::{ConvertedOrder, Error, error};

impl CheckResult {
    fn add(&mut self, label: String, item: Option<String>, example: String) {
        self.cases
            .entry(label)
            .or_insert(Case {
                count: 0,
                item,
                example,
            })
            .count += 1;
    }

    fn report(
        self,
        report: &mut Report,
        letter: char,
        order_type: Option<&str>,
        counts: &str,
    ) -> std::fmt::Result {
        let failures = self.failures();
        report.passed &= failures == 0;
        let status = if failures == 0 { "PASS" } else { "FAIL" };
        write!(report.details, "{letter} ")?;
        if let Some(order_type) = order_type {
            write!(report.details, "{order_type} ")?;
        }
        writeln!(report.details, "{status} {counts} failures={failures}")?;
        for (label, case) in &self.cases {
            writeln!(
                report.details,
                "  {label} count={} example {}",
                case.count, case.example
            )?;
        }
        report
            .checks
            .entry(letter)
            .or_default()
            .cases
            .extend(self.cases);
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Notices {
    calls: usize,
    changes: usize,
    assignments: usize,
    cases: CheckResult,
}

impl Notices {
    pub(super) async fn record(
        &mut self,
        pool: &PgPool,
        id: Uuid,
        order: ConvertedOrder,
    ) -> Result<(), Error> {
        self.calls += 1;
        if order.availability_change.is_none() && order.fallback_assignments.is_empty() {
            return Ok(());
        }
        let (item, site, planned): (String, String, Uuid) = sqlx::query_as(
            "SELECT i.number, l.number, f.origin_planned_order_id
             FROM mrp_firm_planned_order f JOIN item i ON i.id = f.item_id
             JOIN location l ON l.id = f.site_location_id WHERE f.id = $1",
        )
        .bind(id)
        .fetch_one(pool)
        .await?;
        let ids = format!(
            "item={item} site={site} planned={planned} firm={id} converted={}",
            order.order_id
        );
        if let Some(change) = order.availability_change {
            self.changes += 1;
            self.cases.add(
                format!("availability_change {:?} {site}", order.order_type),
                None,
                format!(
                    "{ids} run1={} run2={}",
                    change.frozen_date, change.operational_date
                ),
            );
        }
        for line in order.fallback_assignments {
            self.assignments += 1;
            self.cases.add(
                format!("fallback_assignment {site}"),
                None,
                format!(
                    "{ids} run1=firm_line:{} line={} run2=operation:{}",
                    line.firm_planned_order_line_id, line.line_number, line.operation_number
                ),
            );
        }
        Ok(())
    }
}

pub(super) async fn evaluate(
    pool: &PgPool,
    first: Uuid,
    second: Uuid,
    notices: Notices,
    report: &mut Report,
) -> Result<(), Error> {
    let orders =
        sqlx::query_as::<_, (String, String, bool, Option<String>)>(include_str!("orders.sql"))
            .bind(first)
            .fetch_all(pool)
            .await?;
    for (order_type, totals, equal, example) in orders {
        let mut cases = CheckResult::default();
        if !equal {
            cases.add(order_type.clone(), None, example.unwrap_or_default());
        }
        cases
            .report(report, 'a', Some(&order_type), &totals)
            .map_err(error::flow)?;
    }

    // A null case denotes a matching pair. Keep it in the comparison count.
    for (label, unit, sql) in [
        ('b', "new_orders", NEW_ORDERS),
        ('c', "converted_excess_messages", EXCESS),
        ('d', "demand_keys", COVERAGE),
        ('e', "item_sites", TOTALS),
    ] {
        let rows = sqlx::query_as::<_, (Option<String>, String, String)>(sql)
            .bind(first)
            .bind(second)
            .fetch_all(pool)
            .await?;
        let counts = format!("{unit}={}", rows.len());
        let mut cases = CheckResult::default();
        for (case, item, example) in rows {
            if let Some(case) = case {
                cases.add(case, Some(item), example);
            }
        }
        cases
            .report(report, label, None, &counts)
            .map_err(error::flow)?;
    }
    notices
        .cases
        .report(
            report,
            'f',
            None,
            &format!(
                "calls={} availability_change={} fallback_assignment={}",
                notices.calls, notices.changes, notices.assignments
            ),
        )
        .map_err(error::flow)
}

const NEW_ORDERS: &str = "
    SELECT concat_ws(' ', p.order_type, p.trigger_type, l.number, rtrim(i.number, '0123456789')),
           i.number,
           format('item=%s site=%s run1=(planned=%s qty=%s) run2=(planned=%s qty=%s available=%s)',
                  i.number, l.number, prev.ids, coalesce(prev.qty, 0), p.id, p.quantity, p.available_date)
    FROM mrp_planned_order p
    LEFT JOIN (
        SELECT item_id, site_location_id, order_type, array_agg(id ORDER BY id) ids, sum(quantity) qty
        FROM mrp_planned_order WHERE mrp_run_id = $1 GROUP BY item_id, site_location_id, order_type
    ) prev USING (item_id, site_location_id, order_type)
    JOIN item i ON i.id = p.item_id JOIN location l ON l.id = p.site_location_id
    WHERE p.mrp_run_id = $2 ORDER BY p.id";

const EXCESS: &str = "
    SELECT DISTINCT ON (m.id)
           concat_ws(' ', m.action_type, s.supply_type, l.number, rtrim(i.number, '0123456789'), po.trigger_type),
           i.number,
           format('item=%s site=%s run1=(planned=%s qty=%s available=%s) firm=%s converted=%s run2=(message=%s supply=%s scheduled=%s suggested=%L date=%s)',
                  i.number, l.number, f.origin_planned_order_id, f.quantity, f.available_date,
                  f.id, coalesce(f.converted_purchase_order_id, f.converted_work_order_id, f.converted_transfer_order_id),
                  m.id, s.id, m.scheduled_qty, m.suggested_qty, m.scheduled_date)
    FROM mrp_action_message m
    JOIN mrp_supply s ON s.mrp_run_id = m.mrp_run_id AND s.id = m.supply_id
    LEFT JOIN purchase_order_line_release rel ON rel.id = s.purchase_order_line_release_id
    LEFT JOIN purchase_order_line pol ON pol.id = coalesce(s.purchase_order_line_id, rel.purchase_order_line_id)
    LEFT JOIN transfer_order_line tol ON tol.id = s.transfer_order_line_id
    JOIN mrp_firm_planned_order f ON f.origin_run_id = $1 AND f.status = 'converted' AND
        (f.id = s.firm_planned_order_id OR f.converted_purchase_order_id = pol.purchase_order_id
         OR f.converted_work_order_id = s.work_order_id
         OR f.converted_transfer_order_id = tol.transfer_order_id)
    JOIN mrp_planned_order po ON po.mrp_run_id = f.origin_run_id AND po.id = f.origin_planned_order_id
    JOIN item i ON i.id = m.item_id JOIN location l ON l.id = m.site_location_id
    WHERE m.mrp_run_id = $2 AND m.action_type IN ('excess_within_horizon', 'cancel', 'decrease_qty')
    ORDER BY m.id, f.id";

const COVERAGE: &str = "
    WITH coverage AS (
        SELECT r.mrp_run_id, r.id, r.item_id, r.site_location_id,
               CASE WHEN r.demand_sales_order_line_id IS NOT NULL THEN 'sales_line'
                    WHEN r.demand_sales_order_line_release_id IS NOT NULL THEN 'release'
                    ELSE 'forecast' END AS source,
               coalesce(r.demand_sales_order_line_id, r.demand_sales_order_line_release_id, r.demand_forecast_id) demand,
               coalesce(sum(p.pegged_qty), 0) pegged, r.uncovered_qty uncovered,
               max(p.effective_avail_date) latest
        FROM mrp_requirement r LEFT JOIN mrp_pegging p
          ON p.mrp_run_id = r.mrp_run_id AND p.requirement_id = r.id
        WHERE r.mrp_run_id IN ($1, $2)
          AND num_nonnulls(r.demand_sales_order_line_id, r.demand_sales_order_line_release_id, r.demand_forecast_id) > 0
        GROUP BY r.mrp_run_id, r.id
    ), lineage AS (
        -- A converted work order may have multiple origins. Use them only in examples.
        SELECT p.mrp_run_id, p.requirement_id,
               array_agg(DISTINCT p.supply_id ORDER BY p.supply_id) supplies,
               array_agg(DISTINCT coalesce(s.planned_order_id, f.origin_planned_order_id)
                         ORDER BY coalesce(s.planned_order_id, f.origin_planned_order_id)) lots
        FROM mrp_pegging p JOIN mrp_supply s ON s.mrp_run_id = p.mrp_run_id AND s.id = p.supply_id
        LEFT JOIN mrp_firm_planned_order f ON f.origin_run_id = $1 AND f.converted_work_order_id = s.work_order_id
        WHERE p.mrp_run_id IN ($1, $2)
        GROUP BY p.mrp_run_id, p.requirement_id
    ), grouped AS (
        -- Phantom components can repeat a key. Keep every tuple, including duplicates.
        SELECT c.mrp_run_id, source, demand, item_id, site_location_id,
               array_agg((pegged, uncovered, latest) ORDER BY pegged, uncovered, latest) tuples,
               min(pegged) pegged, min(uncovered) uncovered, min(latest) latest,
               string_agg(format('(req=%s pegged=%s uncovered=%s latest=%L supplies=%s lots=%s)',
                          c.id, pegged, uncovered, latest, supplies, lots), ', ' ORDER BY pegged, uncovered, latest, c.id) example
        FROM coverage c LEFT JOIN lineage x ON x.mrp_run_id = c.mrp_run_id AND x.requirement_id = c.id
        GROUP BY c.mrp_run_id, source, demand, item_id, site_location_id
    )
    SELECT CASE WHEN a.tuples IS NULL THEN source || ' missing run1'
                WHEN b.tuples IS NULL THEN source || ' missing run2'
                WHEN a.tuples = b.tuples THEN NULL
                WHEN cardinality(a.tuples) <> cardinality(b.tuples) THEN source || ' requirement count'
                WHEN cardinality(a.tuples) > 1 THEN source || ' coverage tuples'
                ELSE concat_ws(' ', source,
                    CASE WHEN a.pegged <> b.pegged THEN 'pegged' END,
                    CASE WHEN a.uncovered <> b.uncovered THEN 'uncovered' END,
                    CASE WHEN b.latest > a.latest THEN 'later' WHEN b.latest < a.latest THEN 'earlier'
                         WHEN a.latest IS DISTINCT FROM b.latest THEN 'date changed to/from null' END)
           END,
           i.number,
           format('item=%s site=%s demand=%s run1=%s run2=%s', i.number, l.number, demand, a.example, b.example)
    FROM (SELECT * FROM grouped WHERE mrp_run_id = $1) a
    FULL JOIN (SELECT * FROM grouped WHERE mrp_run_id = $2) b USING (source, demand, item_id, site_location_id)
    JOIN item i ON i.id = item_id JOIN location l ON l.id = coalesce(a.site_location_id, b.site_location_id)
    ORDER BY demand";

const TOTALS: &str = "
    WITH totals AS (
        SELECT item_id, site_location_id,
               sum(required_qty) FILTER (WHERE mrp_run_id = $1) qty1,
               sum(required_qty) FILTER (WHERE mrp_run_id = $2) qty2
        FROM mrp_requirement WHERE mrp_run_id IN ($1, $2) GROUP BY item_id, site_location_id
    )
    SELECT CASE WHEN qty1 IS DISTINCT FROM qty2 THEN concat_ws(' ', rtrim(i.number, '0123456789'), l.number,
                  CASE WHEN coalesce(qty1, 0) < coalesce(qty2, 0) THEN 'increase' ELSE 'decrease' END) END,
           i.number,
           format('item=%s (%s) site=%s (%s) run1=%s run2=%s',
                  i.number, t.item_id, l.number, t.site_location_id, coalesce(qty1, 0), coalesce(qty2, 0))
    FROM totals t JOIN item i ON i.id = t.item_id JOIN location l ON l.id = t.site_location_id
    ORDER BY i.number, l.number";

WITH run AS (
    SELECT id, mrp_run_id, planning_timezone, material_scope, max_days_early,
           explained AND supply_links='shared' AND material_mode='on' AS shared FROM sched_run WHERE id = $1
), operations AS (
    -- Filter both tables through run so PostgreSQL estimates an average run size.
    -- Before ANALYZE, seeing the new ID at planning time can make it estimate
    -- one order and recompute all operation finishes for every order.
    SELECT sched_run_id, sched_order_id,
           CASE WHEN bool_and(status = 'scheduled' AND scheduled_end_at IS NOT NULL)
                THEN max(scheduled_end_at) END AS finish
    FROM sched_operation_schedule
    WHERE sched_run_id = (SELECT id FROM run)
    GROUP BY sched_run_id, sched_order_id
), orders AS (
    -- An ejected order may have no operations. Its finish is also unknown.
    SELECT o.work_order_id, o.firm_planned_order_id, o.planned_order_id, a.finish,
           CASE WHEN a.finish > o.due_at
                THEN ceil(extract(epoch FROM a.finish - o.due_at) / 86400) END AS days_late
    FROM sched_order o
    LEFT JOIN operations a ON a.sched_run_id = o.sched_run_id AND a.sched_order_id = o.id
    WHERE o.sched_run_id = (SELECT id FROM run)
), order_summary AS (
    SELECT count(*) AS total, count(*) FILTER (WHERE finish IS NULL) AS unscheduled,
           count(days_late) AS late, trim_scale(avg(days_late)) AS average_days_late,
           max(days_late) AS max_days_late
    FROM orders
), transfers AS (
    SELECT planned_order_id, firm_planned_order_id, transfer_order_line_id, status, available_at,
           CASE WHEN late_s > 0 THEN ceil(late_s / 86400.0) END AS days_late
    FROM sched_transfer
    WHERE sched_run_id = (SELECT id FROM run)
), transfer_summary AS (
    SELECT count(*) AS total, count(*) FILTER (WHERE status = 'unscheduled') AS unscheduled,
           count(days_late) AS late, trim_scale(avg(days_late)) AS average_days_late,
           max(days_late) AS max_days_late
    FROM transfers
), production AS (
    -- A peg can predate firming and conversion. Match the identity recorded in
    -- this schedule, even if the order has since changed status.
    SELECT s.mrp_run_id, s.id, coalesce(p.finish, f.finish, w.finish) AS finish
    FROM mrp_supply s
    LEFT JOIN mrp_planned_order plan ON plan.mrp_run_id = s.mrp_run_id AND plan.id = s.planned_order_id
    LEFT JOIN mrp_firm_planned_order firm ON firm.id = s.firm_planned_order_id
    LEFT JOIN mrp_firm_planned_order claim ON claim.origin_run_id = s.mrp_run_id
                                         AND claim.origin_planned_order_id = s.planned_order_id
    -- Discard null keys before PostgreSQL sorts the orders for each join.
    LEFT JOIN orders p ON p.planned_order_id IS NOT NULL
                      AND p.planned_order_id = s.planned_order_id
    LEFT JOIN orders f ON f.firm_planned_order_id IS NOT NULL
                      AND f.firm_planned_order_id = coalesce(s.firm_planned_order_id, claim.id)
    LEFT JOIN orders w ON w.work_order_id IS NOT NULL
                      AND w.work_order_id = coalesce(s.work_order_id, firm.converted_work_order_id,
                                                     claim.converted_work_order_id)
    WHERE s.mrp_run_id = (SELECT mrp_run_id FROM run)
      AND (s.work_order_id IS NOT NULL OR firm.order_type = 'work' OR plan.order_type = 'work')
    -- Keep PostgreSQL from pushing each sales peg into these joins and
    -- scanning all orders per peg before the first ANALYZE. OFFSET 0 keeps
    -- this subquery separate without materializing every supply.
    OFFSET 0
), arrivals AS MATERIALIZED (
    -- Match a transfer like production, but keep only those in this schedule.
    -- A transfer without a row had nothing left to dispatch, was closed or comes
    -- from outside the MRP scope. The scheduler treats it as external supply too.
    -- Goods in transit have the same line ID as the balance to dispatch.
    -- Before the first ANALYZE, PostgreSQL would repeat these joins for each peg.
    SELECT s.mrp_run_id, s.id, coalesce(p.available_at, f.available_at, l.available_at) AS finish
    FROM mrp_supply s
    LEFT JOIN mrp_firm_planned_order firm ON firm.id = s.firm_planned_order_id
    LEFT JOIN mrp_firm_planned_order claim ON claim.origin_run_id = s.mrp_run_id
                                         AND claim.origin_planned_order_id = s.planned_order_id
    -- Conversion puts the whole quantity on line 1.
    LEFT JOIN transfer_order_line converted
        ON converted.transfer_order_id = coalesce(firm.converted_transfer_order_id,
                                                  claim.converted_transfer_order_id)
       AND converted.line_number = 1
       AND converted.item_id = coalesce(firm.item_id, claim.item_id)
       AND converted.demand_pool_id = coalesce(firm.demand_pool_id, claim.demand_pool_id)
    LEFT JOIN transfers p ON p.planned_order_id IS NOT NULL
                         AND p.planned_order_id = s.planned_order_id
    LEFT JOIN transfers f ON f.firm_planned_order_id IS NOT NULL
                         AND f.firm_planned_order_id = coalesce(s.firm_planned_order_id, claim.id)
    LEFT JOIN transfers l ON l.transfer_order_line_id IS NOT NULL
                         AND l.transfer_order_line_id = coalesce(s.transfer_order_line_id, converted.id)
    WHERE s.mrp_run_id = (SELECT mrp_run_id FROM run)
      AND s.supply_type <> 'transfer_in_transit'
      AND coalesce(p.planned_order_id, f.firm_planned_order_id, l.transfer_order_line_id) IS NOT NULL
), supplies AS (
    SELECT mrp_run_id, id, finish, true AS made FROM production
    UNION ALL
    SELECT mrp_run_id, id, finish, false FROM arrivals
), midnights AS MATERIALIZED (
    -- Advance the local date before applying the time zone.
    -- If midnight occurs twice, use the first one as in capacity_days.sql.
    SELECT r.need_date,
           least((r.need_date + 1)::timestamp AT TIME ZONE run.planning_timezone,
                 ((r.need_date + 1 - interval '1 microsecond') AT TIME ZONE run.planning_timezone)
                     + interval '1 microsecond') AS end_at
    FROM run
    JOIN mrp_requirement r ON r.mrp_run_id = run.mrp_run_id
    WHERE r.demand_sales_order_line_id IS NOT NULL OR r.demand_sales_order_line_release_id IS NOT NULL
    GROUP BY r.need_date, run.planning_timezone
), lines AS (
    -- Keep lines with only external supply in the total. Compare each release
    -- before grouping, so a later need cannot hide an earlier missed date.
    SELECT bool_or(p.made) AS made, bool_or(NOT p.made) AS transferred,
           bool_and(p.finish IS NOT NULL) FILTER (WHERE p.id IS NOT NULL) AS evaluated,
           max(p.finish - d.end_at) AS delay
    FROM run
    JOIN mrp_requirement r ON r.mrp_run_id = run.mrp_run_id
    JOIN midnights d ON d.need_date = r.need_date
    LEFT JOIN sales_order_line_release rel ON rel.id = r.demand_sales_order_line_release_id
    LEFT JOIN mrp_pegging peg ON peg.mrp_run_id = r.mrp_run_id AND peg.requirement_id = r.id
    LEFT JOIN supplies p ON p.mrp_run_id = peg.mrp_run_id AND p.id = peg.supply_id
    -- Phantom components inherit the sale but their supply is indirect.
    WHERE NOT run.shared AND r.parent_requirement_id IS NULL
      AND (r.demand_sales_order_line_id IS NOT NULL OR r.demand_sales_order_line_release_id IS NOT NULL)
    GROUP BY coalesce(r.demand_sales_order_line_id, rel.sales_order_line_id)
    UNION ALL
    SELECT coalesce(s.made,s.last_operation_id IS NOT NULL OR s.last_order_id IS NOT NULL),
           coalesce(s.transferred,s.last_transfer_id IS NOT NULL), s.status='scheduled', s.late_s * interval '1 second'
    FROM run JOIN sched_sale s ON s.sched_run_id=run.id WHERE run.shared
    UNION ALL
    SELECT NULL,NULL,NULL,NULL
    FROM run JOIN mrp_requirement r ON r.mrp_run_id=run.mrp_run_id
    LEFT JOIN sales_order_line_release rel ON rel.id=r.demand_sales_order_line_release_id
    WHERE run.shared AND r.parent_requirement_id IS NULL
      AND coalesce(r.demand_sales_order_line_id,rel.sales_order_line_id) IS NOT NULL
      AND NOT EXISTS(SELECT FROM sched_sale s WHERE s.sched_run_id=run.id
          AND s.sales_order_line_id=coalesce(r.demand_sales_order_line_id,rel.sales_order_line_id))
    GROUP BY coalesce(r.demand_sales_order_line_id,rel.sales_order_line_id)
), sales_summary AS (
    SELECT count(*) AS total, count(*) FILTER (WHERE made) AS made,
           count(*) FILTER (WHERE transferred) AS transferred,
           count(*) FILTER (WHERE evaluated) AS evaluated,
           count(*) FILTER (WHERE NOT evaluated) AS unscheduled,
           count(days_late) AS late, trim_scale(avg(days_late)) AS average_days_late,
           max(days_late) AS max_days_late
    FROM (
        SELECT made, transferred, evaluated, CASE WHEN evaluated AND delay > interval '0'
               THEN ceil(extract(epoch FROM delay) / 86400) END AS days_late
        FROM lines
        -- Evaluate days_late once per line for count, average and maximum.
        OFFSET 0
    ) measured
)
SELECT row_to_json(summary)::text FROM (
    SELECT run.id AS run_id, m.id AS mrp_run_id, m.plan_capacity, run.material_scope, run.max_days_early,
           order_summary AS orders, transfer_summary AS transfers,
           CASE WHEN m.id IS NOT NULL THEN sales_summary END AS sales_lines
    FROM run
    LEFT JOIN mrp_run m ON m.id = run.mrp_run_id
    CROSS JOIN order_summary
    CROSS JOIN transfer_summary
    CROSS JOIN sales_summary
) summary

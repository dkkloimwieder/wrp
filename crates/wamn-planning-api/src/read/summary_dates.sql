WITH run AS (
    SELECT id, mrp_run_id, planning_timezone, material_scope, max_days_early,
           explained AND supply_links='shared' AND material_mode='on' AS shared FROM sched_run WHERE id = $1
), local_dates AS (
    SELECT DISTINCT r.need_date + 1 AS day, run.planning_timezone AS zone
    FROM run
    JOIN mrp_requirement r ON r.mrp_run_id = run.mrp_run_id
    WHERE r.demand_sales_order_line_id IS NOT NULL OR r.demand_sales_order_line_release_id IS NOT NULL
)

-- Keep running operations in the MRP load. Multiple executions of one
-- operation contribute progress to the same target.
WITH steps AS (
    SELECT w.id AS work_order_id, w.quantity, w.start_qty, w.built_quantity,
           w.uom_id AS order_unit, i.uom_type_id, w.subsidiary_id,
           -- As for a firm order, a job from a past due lot searches forward. A new
           -- planned end replaces this rule.
           coalesce(late.required_release_date,
                    (coalesce(w.planned_end_at, w.required_completion_at) AT TIME ZONE $1)::date) AS receipt_date,
           o.id AS work_operation_id, o.bom_operation_id, o.work_center_id,
           o.line_number, coalesce(o.number, w.number) AS number, o.setup_time, o.run_rate,
           o.quantity AS target, coalesce(o.uom_id, w.uom_id) AS unit
    FROM work_order w JOIN work_order_status ws ON ws.id = w.status_id AND ws.open
    JOIN item i ON i.id = w.item_id
    LEFT JOIN work_order_operation o ON o.work_order_id = w.id
    LEFT JOIN LATERAL (
        SELECT max(p.required_release_date) AS required_release_date
        FROM mrp_firm_planned_order f
        JOIN mrp_planned_order p ON p.mrp_run_id = f.origin_run_id AND p.id = f.origin_planned_order_id
        WHERE f.converted_work_order_id = w.id AND p.past_due
          AND (w.planned_end_at AT TIME ZONE $1)::date = f.receipt_date
    ) late ON true
    LEFT JOIN work_order_operation_status os ON os.id = o.status_id
    WHERE os.open OR (o.id IS NULL AND w.quantity > w.built_quantity)
)

-- Keep running operations in the MRP load. Multiple executions of one
-- operation contribute progress to the same target.
WITH stored AS (
    SELECT f.converted_work_order_id AS job_id, f.release_date, f.receipt_date, f.quantity,
           array_agg(DISTINCT (h.bom_operation_id, h.work_center_id)
                     ORDER BY (h.bom_operation_id, h.work_center_id)) AS operations
    FROM mrp_firm_planned_order f
    JOIN mrp_firm_planned_order_load h ON h.firm_planned_order_id = f.id
    WHERE f.converted_work_order_id IS NOT NULL
    GROUP BY f.id
), jobs AS (
    SELECT w.id, w.quantity, w.built_quantity, w.uom_id, i.uom_type_id,
           coalesce(w.planned_end_at, w.required_completion_at) AS receipt_at
    FROM work_order w JOIN work_order_status ws ON ws.id = w.status_id
    JOIN item i ON i.id = w.item_id
    JOIN unit_of_measure u ON u.id = w.uom_id
    CROSS JOIN system_setting t
    WHERE ws.open AND ($1::uuid IS NULL OR w.subsidiary_id = $1)
      -- Unchanged conversions already have their days, even at a now closed center.
      AND NOT EXISTS (
          SELECT FROM stored h WHERE h.job_id = w.id
            AND h.quantity = w.quantity * u.conversion_rate
            AND h.release_date = (w.planned_start_at AT TIME ZONE t.timezone)::date
            AND h.receipt_date = (w.planned_end_at AT TIME ZONE t.timezone)::date
            AND h.operations = ARRAY(
                SELECT (o.bom_operation_id, o.work_center_id) FROM work_order_operation o
                WHERE o.work_order_id = w.id ORDER BY o.bom_operation_id, o.work_center_id
            )
      )
), steps AS (
    SELECT w.id AS work_order_id, w.quantity, w.built_quantity,
           w.uom_id AS order_unit, w.uom_type_id,
           o.id AS work_operation_id, o.work_center_id, o.run_rate,
           o.quantity AS target, coalesce(o.uom_id, w.uom_id) AS unit
    FROM jobs w JOIN work_order_operation o ON o.work_order_id = w.id
    JOIN work_order_operation_status os ON os.id = o.status_id AND os.open
)

-- Keep running operations in the MRP load. Multiple executions of one
-- operation contribute progress to the same target.
WITH steps AS (
    SELECT w.id AS work_order_id, w.quantity, w.start_qty, w.built_quantity,
           w.uom_id AS order_unit, i.uom_type_id, w.subsidiary_id,
           (coalesce(w.planned_end_at, w.required_completion_at) AT TIME ZONE $1)::date AS receipt_date,
           o.id AS work_operation_id, o.bom_operation_id, o.work_center_id,
           o.line_number, coalesce(o.number, w.number) AS number, o.setup_time, o.run_rate,
           o.quantity AS target, coalesce(o.uom_id, w.uom_id) AS unit,
           lost.scrapped_before, w.scrapped_quantity - lost.scrapped_before AS scrapped_from
    FROM work_order w JOIN work_order_status ws ON ws.id = w.status_id AND ws.open
    JOIN item i ON i.id = w.item_id
    LEFT JOIN work_order_operation o ON o.work_order_id = w.id
    LEFT JOIN work_order_operation_status os ON os.id = o.status_id
    CROSS JOIN LATERAL (
        -- OFFSET 0 keeps one result for each row, so PostgreSQL does not repeat this sum.
        -- Most orders have no scrap.
        SELECT CASE WHEN w.scrapped_quantity > 0 THEN (
                   SELECT coalesce(sum(b.scrapped_quantity), 0) FROM work_order_operation b
                   WHERE b.work_order_id = w.id AND b.line_number < o.line_number)
               ELSE 0 END AS scrapped_before OFFSET 0
    ) lost
    WHERE os.open OR (o.id IS NULL AND w.quantity > w.built_quantity)
)

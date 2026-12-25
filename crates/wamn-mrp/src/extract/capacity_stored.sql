-- Do not join daily rows to executions. Only a unique, unchanged conversion
-- can inherit the firm's bookings. Include closed steps in the identity check. Lost units
-- reduce the order quantity, but the bookings still belong to the units started.
WITH firms AS (
    SELECT f.*, count(*) OVER (PARTITION BY converted_work_order_id) AS links
    FROM mrp_firm_planned_order f
    WHERE status IN ('firmed', 'converted') AND order_type = 'work'
), eligible AS (
    SELECT f.id, f.converted_work_order_id AS job
    FROM firms f
    LEFT JOIN work_order w ON w.id = f.converted_work_order_id
    LEFT JOIN work_order_status ws ON ws.id = w.status_id
    LEFT JOIN unit_of_measure u ON u.id = w.uom_id
    WHERE f.status = 'firmed' OR (
        ws.open AND f.links = 1 AND w.item_id = f.item_id AND w.site_location_id = f.site_location_id
        AND w.bom_revision_id = f.bom_revision_id
        AND w.quantity * u.conversion_rate
            = least(f.quantity, f.start_qty - w.scrapped_quantity * u.conversion_rate)
        AND w.start_qty * u.conversion_rate = f.start_qty
        AND (w.planned_start_at AT TIME ZONE $1)::date = f.release_date
        AND (w.planned_end_at AT TIME ZONE $1)::date = f.receipt_date
        AND ARRAY(
            SELECT (o.bom_operation_id, o.work_center_id,
                    (o.planned_start_at AT TIME ZONE $1)::date, (o.planned_end_at AT TIME ZONE $1)::date,
                    coalesce(o.quantity * ou.conversion_rate, w.start_qty * u.conversion_rate))
            FROM work_order_operation o
            JOIN unit_of_measure ou ON ou.id = coalesce(o.uom_id, w.uom_id)
            WHERE o.work_order_id = w.id ORDER BY o.bom_operation_id
        ) = ARRAY(
            SELECT (h.bom_operation_id, h.work_center_id, f.release_date, f.receipt_date, f.start_qty)
            FROM mrp_firm_planned_order_load h
            WHERE h.firm_planned_order_id = f.id
            GROUP BY h.bom_operation_id, h.work_center_id ORDER BY h.bom_operation_id
        )
    )
)
-- Check chronology in work order sequence, independent of later BOM edits.
SELECT f.id AS firm_id, f.job, h.bom_operation_id, h.work_center_id,
       array_agg((h.load_date, h.load_s) ORDER BY h.load_date) AS days
FROM eligible f JOIN mrp_firm_planned_order_load h ON h.firm_planned_order_id = f.id
LEFT JOIN work_order_operation o ON o.work_order_id = f.job AND o.bom_operation_id = h.bom_operation_id
GROUP BY f.id, f.job, h.bom_operation_id, h.work_center_id, o.line_number
ORDER BY f.id, o.line_number, h.bom_operation_id

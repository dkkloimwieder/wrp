-- Read stored facts in base units. Keep every operation, including closed
-- operations and running work that has no place in a new schedule.
SELECT w.id AS job,w.number AS order_number, o.id,o.number AS name, w.start_qty*u.conversion_rate AS started,
       w.quantity*u.conversion_rate AS promised, w.built_quantity*u.conversion_rate AS built,
       u.conversion_rate AS rate, y.whole_units AS whole,
       o.operation_yield_pct AS yield_pct, o.scrapped_quantity*u.conversion_rate AS scrap,
       NOT os.open AS finished, CASE WHEN t.uom_type_id=i.uom_type_id THEN o.quantity*t.conversion_rate END AS target,
       coalesce(e.completed,0) AS completed, coalesce(e.bad,'{}') AS bad
FROM work_order w JOIN work_order_status ws ON ws.id=w.status_id
JOIN item i ON i.id=w.item_id JOIN unit_of_measure_type y ON y.id=i.uom_type_id
JOIN unit_of_measure wu ON wu.id=w.uom_id
CROSS JOIN LATERAL (SELECT CASE WHEN wu.uom_type_id=i.uom_type_id THEN wu.conversion_rate ELSE 1 END AS conversion_rate) u
JOIN work_order_operation o ON o.work_order_id=w.id
JOIN work_order_operation_status os ON os.id=o.status_id
JOIN unit_of_measure t ON t.id=coalesce(o.uom_id,w.uom_id)
LEFT JOIN (
    SELECT ex.work_order_operation_id,
           sum(ex.completed_quantity*eu.conversion_rate) FILTER (WHERE eu.uom_type_id=ei.uom_type_id) AS completed,
           array_agg(eu.code) FILTER (WHERE ex.uom_id IS NOT NULL AND eu.uom_type_id<>ei.uom_type_id) AS bad
    FROM production_execution_operation ex
    JOIN work_order_operation eo ON eo.id=ex.work_order_operation_id
    JOIN work_order ew ON ew.id=eo.work_order_id JOIN item ei ON ei.id=ew.item_id
    JOIN unit_of_measure eu ON eu.id=coalesce(ex.uom_id,eo.uom_id,ew.uom_id)
    WHERE $1::uuid IS NULL OR ew.id=$1
    GROUP BY ex.work_order_operation_id
) e ON e.work_order_operation_id=o.id
WHERE ($1::uuid IS NULL AND ws.open) OR w.id=$1 ORDER BY w.id,o.line_number

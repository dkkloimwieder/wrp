-- Read all input lines of open jobs or one locked order.
SELECT w.number AS order_number, o.line_number AS operation_number, l.line_number,
       l.id, o.work_order_id, l.item_id, w.site_location_id,
       l.demand_pool_id, l.bom_operation_line_id, l.uom_id,
       coalesce(f.mrp_start_date,f.release_date,(coalesce(o.planned_start_at, w.planned_start_at)
                 AT TIME ZONE $1::text)::date, $2::date) AS need_date,
       o.id AS operation_id, i.number AS item, os.open AND ls.open AS active,
       l.expected_quantity, l.quantity_per_unit, l.component_yield_pct, l.variable_consumption,
       trim_scale(l.ratio_numerator) AS numerator, trim_scale(l.ratio_denominator) AS denominator,
       CASE WHEN l.expected_quantity IS NULL AND l.quantity_per_unit > 0
            THEN l.number END AS ratio_line,
       l.consumed_quantity, u.conversion_rate, y.whole_units, EXISTS (
           SELECT 1 FROM allocation_line a WHERE a.demand_work_order_operation_line_id = l.id
       ) AS referenced
FROM work_order w
LEFT JOIN mrp_firm_planned_order f ON f.converted_work_order_id=w.id
JOIN work_order_status ws ON ws.id = w.status_id
JOIN work_order_operation o ON o.work_order_id = w.id
JOIN work_order_operation_status os ON os.id = o.status_id
JOIN work_order_operation_line l ON l.work_order_operation_id = o.id
JOIN work_order_operation_line_status ls ON ls.id = l.status_id
JOIN work_order_operation_line_type t ON t.id = l.type_id
LEFT JOIN item i ON i.id = l.item_id
LEFT JOIN unit_of_measure_type y ON y.id = i.uom_type_id
LEFT JOIN unit_of_measure u ON u.id = l.uom_id AND u.uom_type_id = i.uom_type_id
WHERE (($3::uuid IS NULL AND ws.open) OR w.id=$3) AND t.code='input'
ORDER BY w.id,o.line_number,l.line_number

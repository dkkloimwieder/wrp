             FROM work_order_operation_line l
             JOIN work_order_operation o ON o.id = l.work_order_operation_id
             JOIN work_order w ON w.id = o.work_order_id
             JOIN work_order_operation_line_type t ON t.id = l.type_id
             JOIN work_order_operation_line_status s ON s.id = l.status_id
             LEFT JOIN item i ON i.id = l.item_id
             LEFT JOIN unit_of_measure u ON u.id = l.uom_id AND u.uom_type_id = i.uom_type_id
             CROSS JOIN LATERAL (
                 -- OFFSET 0 keeps one result for each row. Without it, PostgreSQL calls open_part_need
                 -- for each line or repeats this sum. Most orders have no scrap.
                 SELECT route_loss(w.start_qty,
                    array_agg(CASE WHEN st.open THEN b.operation_yield_pct ELSE 100 END ORDER BY b.line_number),
                    array_agg(b.scrapped_quantity ORDER BY b.line_number),
                    array_agg(CASE WHEN st.open AND b.operation_yield_pct < 100 THEN (
                        SELECT sum(e.completed_quantity * u.conversion_rate) / wu.conversion_rate
                        FROM production_execution_operation e
                        JOIN unit_of_measure u ON u.id=coalesce(e.uom_id,b.uom_id,w.uom_id)
                        JOIN unit_of_measure wu ON wu.id=w.uom_id AND wu.uom_type_id=u.uom_type_id
                        WHERE e.work_order_operation_id=b.id GROUP BY wu.conversion_rate
                    ) END ORDER BY b.line_number)) AS scrapped_before,
                    coalesce(sum(b.scrapped_quantity),0) AS posted
             FROM work_order_operation b JOIN work_order_operation_status st ON st.id=b.status_id
             WHERE b.work_order_id=w.id AND b.line_number < o.line_number
               AND (b.scrapped_quantity > 0 OR b.operation_yield_pct < 100) OFFSET 0
             ) lost
             LEFT JOIN unit_of_measure_type y ON y.id = u.uom_type_id
             CROSS JOIN LATERAL (SELECT CASE WHEN l.ratio_numerator IS NOT NULL
                AND part_balance(l.ratio_numerator * w.start_qty,l.ratio_denominator,y.whole_units) = l.expected_quantity
                THEN l.ratio_numerator * w.start_qty / l.ratio_denominator
                ELSE l.expected_quantity END * 100 / l.component_yield_pct AS gross OFFSET 0) g
             CROSS JOIN LATERAL (
                 -- MRP reads the same need, also after a loss at an earlier operation.
                 SELECT open_part_need(l.expected_quantity, l.quantity_per_unit, l.component_yield_pct,
                                       l.consumed_quantity, u.conversion_rate, y.whole_units, w.start_qty,
                                       lost.scrapped_before,l.ratio_numerator,l.ratio_denominator) AS remaining
             ) q

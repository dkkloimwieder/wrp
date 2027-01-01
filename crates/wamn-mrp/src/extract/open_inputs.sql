-- Open material inputs of open jobs. $1 is the planning timezone and $2 the planning date.
-- Units that were lost at an earlier operation need no parts at the later ones.
WITH inputs AS (
    SELECT w.number AS order_number, o.line_number AS operation_number, l.line_number,
           l.id, o.work_order_id, l.item_id, w.site_location_id,
           l.demand_pool_id, l.bom_operation_line_id, l.uom_id,
           coalesce(f.mrp_start_date,f.release_date,(coalesce(o.planned_start_at, w.planned_start_at)
                     AT TIME ZONE $1::text)::date, $2::date) AS need_date,
           g.gross,
           l.expected_quantity, l.quantity_per_unit, l.component_yield_pct, w.start_qty,
           lost.scrapped_before, l.ratio_numerator, l.ratio_denominator,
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
    CROSS JOIN LATERAL (
        -- Pass a column to open_need so PostgreSQL can inline it.
        SELECT CASE WHEN l.ratio_numerator IS NOT NULL
                AND part_balance(l.ratio_numerator * w.start_qty,l.ratio_denominator,y.whole_units) = l.expected_quantity
                THEN l.ratio_numerator * w.start_qty / l.ratio_denominator
                ELSE l.expected_quantity END * 100 / l.component_yield_pct AS gross OFFSET 0
    ) g
    WHERE ws.open AND os.open AND ls.open AND t.code = 'input'
), balances AS (
    SELECT i.*, open_part_need(i.expected_quantity, i.quantity_per_unit, i.component_yield_pct,
                               i.consumed_quantity, i.conversion_rate, i.whole_units,
                               i.start_qty, i.scrapped_before,i.ratio_numerator,i.ratio_denominator) AS quantity
    FROM inputs i
    WHERE i.ratio_line IS NOT NULL
       OR (i.item_id IS NOT NULL AND i.gross > i.consumed_quantity)
), open_inputs AS (
    -- Skip a rounded zero only when the original gross was representable.
    -- Keep missing conversions and initially vanishing inputs for validation.
    SELECT * FROM balances
    WHERE quantity IS DISTINCT FROM 0 OR open_need(gross * conversion_rate, whole_units) = 0
)

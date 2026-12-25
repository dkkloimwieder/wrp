-- Open material inputs of open jobs. $1 is the planning timezone and $2 the planning date.
WITH inputs AS (
    SELECT w.number AS order_number, o.line_number AS operation_number, l.line_number,
           l.id, o.work_order_id, l.item_id, w.site_location_id,
           l.demand_pool_id, l.bom_operation_line_id, l.uom_id,
           coalesce((coalesce(o.planned_start_at, w.planned_start_at)
                     AT TIME ZONE $1::text)::date, $2::date) AS need_date,
           l.expected_quantity * (1 + l.scrap_allowance_rate) AS gross,
           CASE WHEN l.expected_quantity IS NULL AND l.quantity_per_unit > 0
                THEN l.number END AS ratio_line,
           l.consumed_quantity, u.conversion_rate, y.whole_units, EXISTS (
               SELECT 1 FROM allocation_line a WHERE a.demand_work_order_operation_line_id = l.id
           ) AS referenced
    FROM work_order w
    JOIN work_order_status ws ON ws.id = w.status_id
    JOIN work_order_operation o ON o.work_order_id = w.id
    JOIN work_order_operation_status os ON os.id = o.status_id
    JOIN work_order_operation_line l ON l.work_order_operation_id = o.id
    JOIN work_order_operation_line_status ls ON ls.id = l.status_id
    JOIN work_order_operation_line_type t ON t.id = l.type_id
    LEFT JOIN item i ON i.id = l.item_id
    LEFT JOIN unit_of_measure_type y ON y.id = i.uom_type_id
    LEFT JOIN unit_of_measure u ON u.id = l.uom_id AND u.uom_type_id = i.uom_type_id
    WHERE ws.open AND os.open AND ls.open AND t.code = 'input'
), balances AS (
    SELECT i.*, open_need((i.gross - i.consumed_quantity) * i.conversion_rate, i.whole_units) AS quantity
    FROM inputs i
    WHERE i.ratio_line IS NOT NULL
       OR (i.item_id IS NOT NULL AND i.gross > i.consumed_quantity)
), open_inputs AS (
    -- Skip a rounded zero only when the original gross was representable.
    -- Keep missing conversions and initially vanishing inputs for validation.
    SELECT * FROM balances
    WHERE quantity IS DISTINCT FROM 0 OR open_need(gross * conversion_rate, whole_units) = 0
)

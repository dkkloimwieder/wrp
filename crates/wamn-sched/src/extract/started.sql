-- Work order w has progress at the snapshot ($1), even without finished goods.
(w.built_quantity > 0 OR w.scrapped_quantity > 0 OR EXISTS (
    SELECT FROM work_order_operation o
    JOIN work_order_operation_status s ON s.id = o.status_id
    WHERE o.work_order_id = w.id AND (
        s.code IN ('started', 'in_progress', 'closed')
        OR EXISTS (
            SELECT FROM production_execution_operation e
            WHERE e.work_order_operation_id = o.id
              AND (e.completed_quantity > 0 OR e.started_at <= $1 OR e.ended_at <= $1)
        )
        OR EXISTS (
            SELECT FROM work_order_operation_line l
            JOIN work_order_operation_line_type t ON t.id = l.type_id
            WHERE l.work_order_operation_id = o.id AND t.code = 'input' AND l.consumed_quantity > 0
        )
    )
))

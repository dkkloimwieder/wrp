-- Steps from a sale back to the root of its tree, at most $3 and one more to see a longer path.
-- Each holder was placed before the work that waited for it, so there is no circle.
WITH RECURSIVE sale AS (
    SELECT * FROM sched_sale WHERE sched_run_id = $1 AND id = $2
), path (position, type, id, own, part_at) AS (
    SELECT 1,
           CASE WHEN last_operation_id IS NOT NULL THEN 'operation'
                WHEN last_transfer_id IS NOT NULL THEN 'transfer' ELSE 'order' END,
           coalesce(last_operation_id, last_transfer_id, last_order_id), true, NULL::timestamptz
    FROM sale WHERE num_nonnulls(last_operation_id, last_transfer_id, last_order_id) = 1
    UNION ALL
    SELECT p.position + 1,
           CASE WHEN r.holder_operation_id IS NOT NULL THEN 'operation'
                WHEN r.holder_transfer_id IS NOT NULL THEN 'transfer'
                WHEN r.holder_item_id IS NOT NULL THEN 'part' ELSE 'order' END,
           coalesce(r.holder_operation_id, r.holder_transfer_id, r.holder_item_id, r.holder_order_id),
           p.own AND r.reason <> 'station',
           -- The latest date of a part that held work is the time at which this work was ready.
           CASE WHEN r.holder_item_id IS NOT NULL THEN r.ready_at END
    FROM path p
    JOIN sched_start_reason r ON r.sched_run_id = $1 AND r.id = p.id
    WHERE p.type IN ('operation', 'transfer') AND p.position <= $3
      AND num_nonnulls(r.holder_operation_id, r.holder_transfer_id, r.holder_item_id, r.holder_order_id) = 1
), steps AS (
    SELECT p.position, p.type, p.id, r.reason, p.own,
           coalesce(o.scheduled_start_at, t.dispatch_at) AS start_at,
           coalesce(o.scheduled_end_at, t.arrival_at, p.part_at) AS end_at,
           r.wait_s, r.holder_due_later
    FROM path p
    LEFT JOIN sched_start_reason r ON r.sched_run_id = $1 AND r.id = p.id
         AND p.type IN ('operation', 'transfer')
    LEFT JOIN sched_operation_schedule o ON o.sched_run_id = $1 AND o.id = p.id AND p.type = 'operation'
    LEFT JOIN sched_transfer t ON t.sched_run_id = $1 AND t.id = p.id AND p.type = 'transfer'
    WHERE p.position <= $3
)
SELECT json_build_object(
    'sale', sale.id,
    'complete', NOT EXISTS (SELECT FROM path WHERE position > $3),
    'steps', coalesce((
        SELECT json_agg(json_build_object(
            'position', position, 'type', type, 'id', id, 'reason', reason, 'own', own,
            'start_at', to_char(start_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"'),
            'end_at', to_char(end_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"'),
            'wait_s', wait_s, 'holder_due_later', holder_due_later
        ) ORDER BY position) FROM steps
    ), '[]')
)::text
FROM sale

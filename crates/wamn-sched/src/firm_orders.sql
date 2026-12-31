SELECT o.planned_order_id FROM sched_run r JOIN sched_order o ON o.sched_run_id=r.id
JOIN sched_operation_schedule a ON a.sched_run_id=r.id AND a.sched_order_id=o.id
JOIN mrp_planned_order p ON p.mrp_run_id=r.mrp_run_id AND p.id=o.planned_order_id
-- Hide the new run ID from the planner until its rows have statistics.
WHERE r.id = (SELECT $1::uuid) AND p.order_type='work'
GROUP BY o.planned_order_id,r.id
HAVING (array_agg(a.status='scheduled' ORDER BY a.line_number))[1]
AND (r.firm_window_days IS NULL OR
     (min(a.scheduled_start_at) AT TIME ZONE r.planning_timezone)::date -
     (r.snapshot_at AT TIME ZONE r.planning_timezone)::date < greatest(1,r.firm_window_days))
ORDER BY o.planned_order_id

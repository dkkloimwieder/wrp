-- Match the current open operations to their identity at publication.
, jobs AS (
    SELECT o.id AS sched_order_id, o.sched_run_id, o.work_order_id, f.id AS firm_id,
           coalesce(o.work_order_id, f.converted_work_order_id) AS job
    FROM sched_order o
    LEFT JOIN mrp_firm_planned_order f ON f.id=o.firm_planned_order_id
        OR f.origin_planned_order_id=o.planned_order_id
    WHERE o.sched_run_id=$3
), needed AS (
    SELECT j.*, j.job AS id, s.work_operation_id AS operation,
           s.bom_operation_id AS bom, s.work_center_id,
           p.remaining, p.target_base - p.before_base AS target, u.conversion_rate,
           (
               SELECT min(e.started_at) FROM production_execution_operation e
               JOIN production_execution h ON h.id=e.production_execution_id
               WHERE e.work_order_operation_id=s.work_operation_id
                 AND h.ended_at IS NULL AND e.ended_at IS NULL AND e.started_at <= $2
           ) AS real_start
    FROM jobs j JOIN steps s ON s.work_order_id=j.job
    JOIN progress p USING (work_operation_id)
    JOIN unit_of_measure u ON u.id=s.unit
    WHERE p.remaining > 0
    UNION ALL
    SELECT j.*, f.id, b.id, b.id, b.work_center_id, 1, 1, 1, NULL
    FROM jobs j JOIN mrp_firm_planned_order f ON f.id=j.firm_id
    JOIN bom_operation b ON b.bom_revision_id=f.bom_revision_id
    JOIN bom_operation_status st ON st.id=b.status_id
    WHERE f.status='firmed' AND st.code='active'
), placed AS (
    SELECT n.id, n.operation,
           least(1, n.remaining / nullif(coalesce(a.remaining_qty * n.conversion_rate, n.target), 0)) AS share,
           n.real_start, n.work_center_id,
           a.id AS slot, a.line_number, a.scheduled_start_at, a.scheduled_end_at,
           bool_and(a.id IS NOT NULL AND a.scheduled_start_at IS NOT NULL
                    AND a.scheduled_end_at IS NOT NULL) OVER (PARTITION BY n.id) AS complete
    FROM needed n LEFT JOIN sched_operation_schedule a
      ON a.sched_run_id=n.sched_run_id AND a.sched_order_id=n.sched_order_id
     AND (a.scheduled_start_at = a.scheduled_end_at OR EXISTS (
         SELECT FROM sched_resource_booking b
         LEFT JOIN sched_resource r ON r.id=b.resource_id
         LEFT JOIN sched_resource_group_member m ON m.resource_id=r.id
         LEFT JOIN sched_resource_group g ON g.id=coalesce(b.group_id,m.group_id)
         WHERE b.sched_run_id=n.sched_run_id AND b.operation_schedule_id=a.id
           AND (r.work_center_id=n.work_center_id OR g.work_center_id=n.work_center_id)
     ))
     AND a.status='scheduled' AND CASE WHEN n.work_order_id IS NULL
          THEN a.bom_operation_id=n.bom ELSE a.work_order_operation_id=n.operation END
), spans AS (
    -- Concurrent resources of one step occupy its center only once.
    SELECT operation_schedule_id AS slot,
           unnest(range_agg(tstzrange(segment_start_at,segment_end_at))) AS span
    FROM sched_resource_booking
    WHERE sched_run_id=$3
    GROUP BY operation_schedule_id
), shift_bounds AS (
    SELECT min(real_start) AS from_at, $2::timestamptz AS to_at,
           $1::text AS zone, true AS exceptions
    FROM placed WHERE complete AND real_start IS NOT NULL
    HAVING count(*) > 0
), capacity_options AS (
    SELECT ARRAY(SELECT DISTINCT work_center_id FROM placed
                 WHERE complete AND real_start IS NOT NULL) AS centers,
           NULL::numeric AS override_pct, true AS published
)

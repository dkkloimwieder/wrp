-- The simulation keeps the last resource in the scheduler's booking
-- order. Stations of one center share a site, so only the escaped
-- resource code varies in the scheduler's key.
, booked AS (
    SELECT DISTINCT ON (b.operation_schedule_id, s.work_center_id)
           b.operation_schedule_id AS slot, s.work_center_id, s.resource_id
    FROM sched_resource_booking b JOIN stations s USING (resource_id)
    JOIN sched_resource r ON r.id = b.resource_id
    WHERE b.sched_run_id = $3
    ORDER BY b.operation_schedule_id, s.work_center_id,
             b.segment_start_at DESC, b.segment_end_at DESC, b.req_line_number DESC,
             replace(replace(r.code, '\', '\\'), '/', '\/') COLLATE "C" DESC
), worked AS (
    SELECT slot, sum(extract(epoch FROM upper(span) - lower(span))) AS elapsed
    FROM (
        -- Without a booked station, count overlapping center shifts once.
        SELECT slot, unnest(range_agg(i.span * tstzrange(p.real_start, $2))) AS span
        FROM placed p LEFT JOIN booked b USING (slot, work_center_id)
        JOIN stations s USING (work_center_id)
        JOIN intervals i ON i.station = s.station
        WHERE p.complete AND p.real_start IS NOT NULL
          AND (s.resource_id = b.resource_id OR (b.slot IS NULL AND s.available))
        GROUP BY slot
    ) open_work
    GROUP BY slot
), booking_bounds AS (
    SELECT day, start_at, lead(start_at) OVER (ORDER BY day) AS end_at
    FROM day_starts
), pair_bounds AS MATERIALIZED (
    SELECT first_day, last_day, b.*
    FROM date_pairs
    CROSS JOIN LATERAL generate_series(0, last_day - first_day + 1) n
    JOIN booking_bounds b ON b.day = first_day + n
), days AS (
    SELECT slot, greatest(b.day, $4::date) AS day,
           sum(extract(epoch FROM least(upper(span), b.end_at)
                                 - greatest(lower(span), b.start_at)))::bigint AS seconds
    FROM booking_dates JOIN pair_bounds b USING (first_day, last_day)
    WHERE greatest(lower(span), b.start_at) < least(upper(span), b.end_at)
    GROUP BY 1, 2
), endpoint_dates AS MATERIALIZED (
    SELECT DISTINCT ON (at_time) at_time, day - (at_time < start_at)::int AS planning_date
    FROM endpoints JOIN day_starts ON day = tomorrow
), loads AS (
    -- Keep later days first. Today takes the rest, including work that
    -- no longer fits between now and the end of today's slot.
    SELECT placed.*, day, seconds, coalesce(elapsed, 0) AS elapsed,
           sum(seconds) OVER (PARTITION BY slot) AS total,
           coalesce(sum(seconds) OVER (PARTITION BY slot ORDER BY day DESC
               ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING), 0) AS later
    FROM placed LEFT JOIN days USING (slot) LEFT JOIN worked USING (slot)
    WHERE complete
)
SELECT id, operation, first_date.planning_date,
       greatest(last_date.planning_date, $4::date), loads.day,
       least(seconds, greatest(0, round(least(total * share, total - elapsed)) - later))::bigint,
       line_number, scheduled_start_at, scheduled_end_at
FROM loads
JOIN endpoint_dates first_date ON first_date.at_time = scheduled_start_at
JOIN endpoint_dates last_date ON last_date.at_time = scheduled_end_at

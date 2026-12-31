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
), days AS (
    -- Keep the latest seconds first. Open work from earlier days belongs to today.
    SELECT slot, greatest(d::date, ($2::timestamptz AT TIME ZONE $1)::date) AS day,
           sum(extract(epoch FROM end_at - start_at))::bigint AS seconds
    FROM spans CROSS JOIN LATERAL generate_series(
        (lower(span) AT TIME ZONE $1)::date::timestamp,
        (upper(span) AT TIME ZONE $1)::date::timestamp, interval '1 day') WITH ORDINALITY AS dates(d, n)
    -- Only convert midnights inside a booking. Use the first one as in capacity_days.sql.
    CROSS JOIN LATERAL (
        SELECT CASE WHEN n = 1 THEN lower(span) ELSE
                   least(d AT TIME ZONE $1,
                         ((d - interval '1 microsecond') AT TIME ZONE $1)
                             + interval '1 microsecond') END AS start_at,
               CASE WHEN d::date = (upper(span) AT TIME ZONE $1)::date THEN upper(span) ELSE
                   least((d + interval '1 day') AT TIME ZONE $1,
                         ((d + interval '1 day' - interval '1 microsecond') AT TIME ZONE $1)
                             + interval '1 microsecond') END AS end_at
    ) bounds
    GROUP BY slot, day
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
SELECT id, operation, (scheduled_start_at AT TIME ZONE $1)::date,
       (greatest(scheduled_end_at, $2) AT TIME ZONE $1)::date, day,
       least(seconds, greatest(0, round(least(total * share, total - elapsed)) - later))::bigint,
       line_number, scheduled_start_at, scheduled_end_at
FROM loads

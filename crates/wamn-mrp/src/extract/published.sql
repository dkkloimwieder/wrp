-- A center can have several stations open at once. Count that time once.
, center_hours AS (
    SELECT work_center_id, unnest(range_agg(span)) AS span
    FROM stations JOIN intervals USING (station)
    GROUP BY work_center_id
), worked AS (
    SELECT slot, sum(extract(epoch FROM upper(span) - greatest(lower(span), real_start))) AS elapsed
    FROM placed JOIN center_hours USING (work_center_id)
    WHERE real_start < upper(span)
    GROUP BY slot
), days AS (
    -- Keep the latest seconds first. Open work from earlier days belongs to today.
    SELECT slot, greatest(d::date, ($2::timestamptz AT TIME ZONE $1)::date) AS day,
           sum(extract(epoch FROM least(upper(span),(d+interval '1 day') AT TIME ZONE $1)
                                 - greatest(lower(span),d AT TIME ZONE $1)))::bigint AS seconds
    FROM spans CROSS JOIN LATERAL generate_series(
        (lower(span) AT TIME ZONE $1)::date::timestamp,
        (upper(span) AT TIME ZONE $1)::date::timestamp,interval '1 day') d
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

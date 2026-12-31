    SELECT day, start_at, lead(start_at) OVER (ORDER BY day) AS end_at,
           lead(start_at, 2) OVER (ORDER BY day) AS following_end_at FROM day_starts
), shifts AS (
    SELECT w.shift_calendar_id, opening AS start_at,
           CASE WHEN w.end_time IS NULL THEN opening + make_interval(secs => w.duration_s)
                WHEN w.start_time = time '24:00' AND w.end_time = time '24:00' THEN dates.following_end_at
                WHEN w.end_time IN (time '00:00', time '24:00') THEN dates.end_at
                ELSE (day + (w.end_time <= w.start_time)::int + w.end_time)
                     AT TIME ZONE b.zone END AS end_at
    FROM shift_bounds b CROSS JOIN dates
    JOIN shift_calendar_window w ON w.weekday = extract(isodow FROM day) - 1
    CROSS JOIN LATERAL (
        SELECT CASE WHEN w.start_time = time '00:00' THEN dates.start_at
                    WHEN w.start_time = time '24:00' THEN dates.end_at
                    ELSE (day + w.start_time) AT TIME ZONE b.zone END AS opening
    ) resolved
    WHERE dates.start_at < dates.end_at
), windows AS (
    SELECT shift_calendar_id, tstzrange(start_at, end_at) AS span, true AS available
    FROM shifts WHERE start_at < end_at
    UNION ALL
    SELECT shift_calendar_id, tstzrange(start_at, end_at), available
    FROM shift_calendar_exception CROSS JOIN shift_bounds b
    WHERE b.exceptions AND start_at < b.to_at AND end_at > b.from_at
), hours AS (
    SELECT station,
           range_agg(span) FILTER (WHERE available)
           - coalesce(range_agg(span) FILTER (WHERE NOT available), '{}') AS open_intervals
    FROM bindings JOIN windows USING (shift_calendar_id) GROUP BY station
), intervals AS (
    SELECT station, r AS span FROM hours CROSS JOIN shift_bounds b
    CROSS JOIN LATERAL unnest(open_intervals * tstzmultirange(tstzrange(b.from_at, b.to_at))) r
)

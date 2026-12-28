-- Expand active calendars for the stations in bindings over shift_bounds.
-- A 24-hour shift can cross two midnights when the next day is short.
-- Resolve both wall times before rejecting windows reversed by a DST gap.
, dates AS (
    SELECT d::date AS day
    FROM shift_bounds b CROSS JOIN LATERAL generate_series(
        date_trunc('day', b.from_at AT TIME ZONE b.zone) - interval '2 days',
        date_trunc('day', b.to_at AT TIME ZONE b.zone) + interval '1 day',
        interval '1 day') d
), shifts AS (
    SELECT w.shift_calendar_id,
           (day + w.start_time) AT TIME ZONE b.zone AS start_at,
           CASE WHEN w.end_time IS NULL THEN
               ((day + w.start_time) AT TIME ZONE b.zone)
                   + make_interval(secs => w.duration_s)
           ELSE (day + (w.end_time <= w.start_time)::int + w.end_time)
                   AT TIME ZONE b.zone END AS end_at
    FROM shift_bounds b CROSS JOIN dates JOIN shift_calendar_window w ON w.weekday = extract(isodow FROM day) - 1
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

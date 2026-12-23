-- Shared by scheduling and MRP. bindings maps each station to its active
-- calendars. $1 and $2 bound the interval, $3 is the planning timezone and
-- $4 enables exceptions (off for a regular week).
-- A 24-hour shift can cross two midnights when the next day is short.
-- Resolve both wall times before rejecting windows reversed by a DST gap.
, dates AS (
    SELECT d::date AS day
    FROM generate_series(
        date_trunc('day', $1::timestamptz AT TIME ZONE $3::text) - interval '2 days',
        date_trunc('day', $2::timestamptz AT TIME ZONE $3::text) + interval '1 day',
        interval '1 day') d
), shifts AS (
    SELECT w.shift_calendar_id,
           (day + w.start_time) AT TIME ZONE $3 AS start_at,
           CASE WHEN w.end_time IS NULL THEN
               ((day + w.start_time) AT TIME ZONE $3)
                   + make_interval(secs => w.duration_s)
           ELSE (day + (w.end_time <= w.start_time)::int + w.end_time)
                   AT TIME ZONE $3 END AS end_at
    FROM dates JOIN shift_calendar_window w ON w.weekday = extract(isodow FROM day) - 1
), windows AS (
    SELECT shift_calendar_id, tstzrange(start_at, end_at) AS span, true AS available
    FROM shifts WHERE start_at < end_at
    UNION ALL
    SELECT shift_calendar_id, tstzrange(start_at, end_at), available
    FROM shift_calendar_exception WHERE $4 AND start_at < $2 AND end_at > $1
), hours AS (
    SELECT station,
           range_agg(span) FILTER (WHERE available)
           - coalesce(range_agg(span) FILTER (WHERE NOT available), '{}') AS open_intervals
    FROM bindings JOIN windows USING (shift_calendar_id) GROUP BY station
), intervals AS (
    SELECT station, r AS span FROM hours
    CROSS JOIN LATERAL unnest(open_intervals * tstzmultirange(tstzrange($1, $2))) r
)

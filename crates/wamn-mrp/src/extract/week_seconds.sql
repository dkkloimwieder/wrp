-- Shared by MRP and scheduling. bindings maps each station to its active
-- calendars. Count the open seconds of a repeating week on the wall clock.
-- Exceptions and clock changes do not count. Intersect the shifts of this
-- week and of the week before with [0, 604800) and merge all calendars.
-- A station without shifts has 0 seconds.
, week_shifts AS (
    SELECT b.station,
           w.weekday * 86400 + extract(epoch FROM w.start_time) AS start_s,
           coalesce(w.duration_s, extract(epoch FROM w.end_time - w.start_time)
                    + (w.end_time <= w.start_time)::int * 86400) AS length_s
    FROM bindings b
    LEFT JOIN shift_calendar_window w ON w.shift_calendar_id = b.shift_calendar_id
), week_hours AS (
    SELECT station,
           range_agg(numrange(start_s - delta, start_s + length_s - delta)
                     * numrange(0, 604800)) FILTER (WHERE start_s IS NOT NULL) AS spans
    FROM week_shifts CROSS JOIN (VALUES (0), (604800)) weeks(delta)
    GROUP BY station
), week_seconds AS (
    SELECT station, coalesce(sum(upper(span) - lower(span)), 0) AS seconds
    FROM week_hours LEFT JOIN LATERAL unnest(spans) span ON true
    GROUP BY station
)

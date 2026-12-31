-- Expand active calendars for the stations in bindings over shift_bounds.
-- A 24-hour shift can cross two midnights when the next day is short.
-- Resolve both wall times before rejecting windows reversed by a DST gap.
, dates AS (
    WITH local_dates AS (
        SELECT d::date AS day, b.zone
        FROM shift_bounds b CROSS JOIN LATERAL generate_series(
            date_trunc('day', b.from_at AT TIME ZONE b.zone) - interval '2 days',
            date_trunc('day', b.to_at AT TIME ZONE b.zone) + interval '2 days',
            interval '1 day') d
    )

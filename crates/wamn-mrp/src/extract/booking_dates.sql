-- After a rollback the clock can show yesterday even though today has
-- started. Include the next date and clip by elapsed time in published.sql.
, booking_dates AS MATERIALIZED (
    SELECT slot, span, (lower(span) AT TIME ZONE $1)::date AS first_day,
           (upper(span) AT TIME ZONE $1)::date AS last_day
    FROM spans
), date_pairs AS MATERIALIZED (
    SELECT DISTINCT first_day, last_day FROM booking_dates
), endpoints AS MATERIALIZED (
    SELECT at_time, (at_time AT TIME ZONE $1)::date + 1 AS tomorrow
    FROM (SELECT scheduled_start_at AS at_time FROM placed WHERE complete
          UNION SELECT scheduled_end_at FROM placed WHERE complete) times
), local_dates AS (
    SELECT first_day + n AS day, $1::text AS zone
    FROM date_pairs
    CROSS JOIN LATERAL generate_series(0, last_day - first_day + 2) n
    -- A zero-duration operation can have no booking. Resolve the next
    -- midnight for both endpoints even when no span covers that date.
    UNION
    SELECT tomorrow, $1::text FROM endpoints
)

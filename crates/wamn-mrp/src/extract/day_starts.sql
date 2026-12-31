-- local_dates supplies day (date) and zone (text). Resolve each date once.
-- A rollback can repeat the end of the previous date too. Try the offset
-- from 24 hours earlier and keep it only if it gives a real midnight.
, day_starts AS MATERIALIZED (
    SELECT l.*,
           CASE WHEN NOT isfinite(day) THEN usual
                WHEN earlier < usual AND earlier AT TIME ZONE zone = day::timestamp THEN earlier
                WHEN usual AT TIME ZONE zone = day::timestamp THEN usual
                -- A gap can straddle midnight. Zone changes have whole seconds.
                -- Search only the skipped time for the first second of the new date.
                ELSE (SELECT t FROM generate_series(
                          usual - ((usual AT TIME ZONE zone) - day::timestamp),
                          usual, interval '1 second') t
                      WHERE (t AT TIME ZONE zone)::date >= day
                      ORDER BY t LIMIT 1)
           END AS start_at
    FROM local_dates l
    CROSS JOIN LATERAL (SELECT day::timestamp AT TIME ZONE zone AS usual) u
    CROSS JOIN LATERAL (
        SELECT usual - (((usual - interval '24 hours') AT TIME ZONE zone) - (day - 1)::timestamp) AS earlier
    ) e
)

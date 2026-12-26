-- PostgreSQL resolves an ambiguous midnight to its later occurrence.
-- The instant immediately after the preceding day gives the earlier one.
, midnights AS (
    SELECT day, least(day::timestamp AT TIME ZONE $3,
                      ((day - interval '1 microsecond') AT TIME ZONE $3)
                          + interval '1 microsecond') AS start_at
    FROM dates
), bounds AS (
    SELECT day, start_at, lead(start_at) OVER (ORDER BY day) AS end_at
    FROM midnights
), station_days AS (
    SELECT station, b.day,
           sum(extract(epoch FROM least(upper(span), b.end_at)
                               - greatest(lower(span), b.start_at))) AS seconds
    FROM intervals
    CROSS JOIN LATERAL generate_series(
        date_trunc('day', lower(span) AT TIME ZONE $3),
        date_trunc('day', upper(span) AT TIME ZONE $3), interval '1 day') d
    JOIN bounds b ON b.day = d::date
    WHERE greatest(lower(span), b.start_at) < least(upper(span), b.end_at)
    GROUP BY station, b.day
), shared AS (
    SELECT resource_id FROM stations WHERE resource_id IS NOT NULL
    GROUP BY resource_id HAVING count(*) > 1
), station_counts AS (
    SELECT work_center_id, number, unlimited, limit_pct, station, count(*) AS copies
    FROM stations
    GROUP BY work_center_id, number, unlimited, limit_pct, station
)
SELECT work_center_id, number, unlimited, d.day,
       floor(coalesce(max(seconds), 0))::bigint AS station_s,
       floor(coalesce(sum(seconds * copies), 0) * limit_pct * 0.01)::bigint AS bucket_s,
       floor(coalesce(sum(seconds * copies), 0))::bigint AS open_s,
       (SELECT count(*) FROM shared) AS shared_resources
FROM station_counts s CROSS JOIN dates d
LEFT JOIN station_days h ON h.station = s.station AND h.day = d.day
WHERE d.day >= ($1 AT TIME ZONE $3)::date AND d.day < ($2 AT TIME ZONE $3)::date
GROUP BY work_center_id, number, unlimited, d.day, limit_pct
ORDER BY work_center_id, d.day

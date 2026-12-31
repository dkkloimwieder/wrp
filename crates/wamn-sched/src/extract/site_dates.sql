-- Keep the date of a skipped day to index cutoffs and transfer days.
WITH local_dates AS (
    SELECT d::date AS day, $3::text AS zone
    FROM generate_series(
        date_trunc('day', $1::timestamptz AT TIME ZONE $3::text),
        date_trunc('day', $2::timestamptz AT TIME ZONE $3::text) + interval '2 days',
        interval '1 day') d
)

, bounds AS (
    SELECT day, start_at AS s, lead(start_at) OVER (ORDER BY day) AS e
    FROM day_starts
), horizon AS (
    SELECT day AS d, s, e FROM bounds
    WHERE s <= $2 AND (e > $1 OR (s = e AND s > $1))
)

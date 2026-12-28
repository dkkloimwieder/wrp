, shift_bounds AS (
    SELECT $1::timestamptz AS from_at, $2::timestamptz AS to_at,
           $3::text AS zone, $4::boolean AS exceptions
)

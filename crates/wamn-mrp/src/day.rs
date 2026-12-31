//! SQL expressions for single dates. Lists use the same day_starts.sql in bulk.

/// Returns a scalar SQL expression for the first instant of a date.
#[macro_export]
macro_rules! day_start_sql {
    ($date:literal, $zone:literal) => {
        concat!(
            "(WITH local_dates AS (SELECT (",
            $date,
            ")::date AS day, (",
            $zone,
            ")::text AS zone)",
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../wamn-mrp/src/extract/day_starts.sql"
            )),
            " SELECT start_at FROM day_starts)"
        )
    };
}

/// Returns the planning date even when the clock has gone back to yesterday.
#[macro_export]
macro_rules! planning_date_sql {
    ($instant:literal, $zone:literal) => {
        concat!(
            "(WITH local_dates AS (SELECT ((",
            $instant,
            ")::timestamptz AT TIME ZONE ",
            $zone,
            ")::date + 1 AS day, (",
            $zone,
            ")::text AS zone)",
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../wamn-mrp/src/extract/day_starts.sql"
            )),
            " SELECT CASE WHEN start_at <= ",
            $instant,
            " THEN day ELSE day - 1 END FROM day_starts)"
        )
    };
}

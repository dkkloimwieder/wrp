-- Load, waiting hours and stops of each work center and week of a case. Each value is first
-- calculated for each trial. percentile_disc is the nearest rank.
WITH center AS (
    SELECT work_center_id, first_day, open_seconds, setup_seconds, run_seconds,
           cardinality(run_seconds) / cardinality(open_seconds) AS trials
    FROM sim_center_daily
    WHERE sim_run_id = $1 AND policy_number = $2 AND condition_number = $3
), open_time AS (
    SELECT work_center_id, date_trunc('week', first_day + (n - 1)::int)::date AS week,
           sum(seconds) AS seconds
    FROM center, unnest(open_seconds) WITH ORDINALITY o(seconds, n)
    GROUP BY 1, 2
), work_time AS (
    -- The trials of the first day come first.
    SELECT work_center_id, (n - 1) % trials + 1 AS trial,
           date_trunc('week', first_day + ((n - 1) / trials)::int)::date AS week,
           sum(setup + run) AS seconds
    FROM center, unnest(setup_seconds, run_seconds) WITH ORDINALITY w(setup, run, n)
    GROUP BY 1, 2, 3
), wait AS (
    SELECT work_center_id, week, n AS trial, waiting, stopped
    FROM sim_center_week, unnest(waiting_seconds, stop_open_seconds)
        WITH ORDINALITY w(waiting, stopped, n)
    WHERE sim_run_id = $1 AND policy_number = $2 AND condition_number = $3
), trial AS (
    SELECT work_center_id, week, open_time.seconds AS open_seconds,
           work_time.seconds * 100 / nullif(open_time.seconds, 0) AS load,
           -- An old run has no waits, and this does not mean zero.
           CASE WHEN $4 THEN coalesce(waiting, 0) / 3600.0 END AS waiting,
           CASE WHEN $4 THEN coalesce(stopped, 0) / 3600.0 END AS stopped
    FROM open_time JOIN work_time USING (work_center_id, week)
    LEFT JOIN wait USING (work_center_id, week, trial)
)
SELECT work_center_id, week, max(open_seconds) / 3600.0 AS open_hours,
       avg(load) AS load_mean, percentile_disc(0.9) WITHIN GROUP (ORDER BY load) AS load_p90,
       avg(waiting) AS waiting_mean,
       percentile_disc(0.9) WITHIN GROUP (ORDER BY waiting) AS waiting_p90,
       avg(stopped) AS stop_mean,
       percentile_disc(0.9) WITHIN GROUP (ORDER BY stopped) AS stop_p90
FROM trial
GROUP BY work_center_id, week
ORDER BY work_center_id, week

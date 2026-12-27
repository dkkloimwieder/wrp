-- Hours held, gap hours and late days behind of each work center and week, with one element for
-- each trial. NULL for a run from before these values, never 0.
ALTER TABLE sim_center_week
    -- The part of waiting_seconds in which other work was on the station, without the stops.
    ADD COLUMN held_seconds bigint[],
    -- Open seconds of the stations without work and without a stop.
    ADD COLUMN gap_seconds bigint[],
    -- Late days of the sales with a need date in the week whose way back waits here behind
    -- another job. One sale counts at several work centers.
    ADD COLUMN late_days_behind bigint[],
    ADD CONSTRAINT sim_center_week_held_ck CHECK (
        num_nulls(held_seconds, gap_seconds, late_days_behind) IN (0, 3)
        AND (held_seconds IS NULL OR (
            cardinality(held_seconds) = cardinality(waiting_seconds)
            AND cardinality(gap_seconds) = cardinality(waiting_seconds)
            AND cardinality(late_days_behind) = cardinality(waiting_seconds)
        ))
    );

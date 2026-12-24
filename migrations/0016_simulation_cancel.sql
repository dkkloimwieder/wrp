-- Cancel of a simulation. The request can come from another process than the run.
-- 0014 already has the indexes for a delete: the primary key of each result table
-- starts with sim_run_id.
ALTER TABLE sim_run
    -- The process of the run reads it with each sign of life.
    ADD COLUMN cancel_requested_at timestamptz,
    DROP CONSTRAINT sim_run_status_check,
    ADD CONSTRAINT sim_run_status_check
        CHECK (status IN ('running', 'completed', 'failed', 'canceled')),
    -- A stored request decides the end of the run. No run is canceled without one.
    ADD CONSTRAINT sim_run_cancel_ck CHECK (
        CASE WHEN cancel_requested_at IS NULL THEN status <> 'canceled'
             ELSE status IN ('running', 'canceled') END
    );

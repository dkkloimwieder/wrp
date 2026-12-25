-- Cases of a simulation: one policy in one condition. A case can fail alone.
ALTER TABLE sim_run
    -- The start data is complete. The rest time counts from here.
    ADD COLUMN calculation_started_at timestamptz,
    -- Wall time of the calculation divided by the replans that were really made.
    -- A run in progress has its speed until now. NULL for a failed or canceled run.
    -- The threads are in the settings.
    ADD COLUMN seconds_per_replan numeric CHECK (seconds_per_replan > 0),
    -- Replans that the open trials of a run in progress probably still make. Each open
    -- trial counts with at least one. NULL before the calculation and after the run.
    ADD COLUMN open_replans integer CHECK (open_replans >= 0),
    -- One checksum for each part of the data: catalog, stock, purchases and sales.
    -- Two runs with equal checksums started with the same data. NULL for an old run.
    ADD COLUMN start_data jsonb CHECK (jsonb_typeof(start_data) = 'object');

-- One row for each policy and condition of a completed run. A completed run without
-- rows is older than this table, and all its cases are completed.
CREATE TABLE sim_case (
    sim_run_id       uuid NOT NULL REFERENCES sim_run(id) ON DELETE CASCADE,
    policy_number    integer NOT NULL CHECK (policy_number >= 1),
    condition_number integer NOT NULL CHECK (condition_number >= 1),
    -- A failed case has no rows in the result tables.
    status           text NOT NULL CHECK (status IN ('completed', 'failed')),
    error_message    text,
    -- [{setting, group, items, changed, not_possible, average_before, average_after}]
    item_changes     jsonb NOT NULL CHECK (jsonb_typeof(item_changes) = 'array'),
    PRIMARY KEY (sim_run_id, policy_number, condition_number),
    CHECK ((status = 'failed') = (error_message IS NOT NULL))
);

-- The rules of the result tables in 0017.
CREATE TRIGGER sim_case_write_guard BEFORE UPDATE OR DELETE ON sim_case
    FOR EACH ROW EXECUTE FUNCTION guard_sim_output();
CREATE TRIGGER sim_case_insert_guard AFTER INSERT ON sim_case REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_sim_output();

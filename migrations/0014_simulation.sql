-- Runs of the factory simulation. The service that owns a run holds a session lock.
CREATE TABLE sim_run (
    id             uuid PRIMARY KEY,
    engine_version text NOT NULL,
    -- The complete settings after all defaults are filled in.
    settings       jsonb NOT NULL CHECK (jsonb_typeof(settings) = 'object'),
    status         text NOT NULL CHECK (status IN ('running', 'completed', 'failed')),
    trials_total   integer NOT NULL CHECK (trials_total >= 1),
    trials_done    integer NOT NULL DEFAULT 0,
    replans_total  integer NOT NULL CHECK (replans_total >= 1),
    replans_done   integer NOT NULL DEFAULT 0,
    started_at     timestamptz NOT NULL DEFAULT now(),
    -- The service writes it about every two seconds, together with the counters.
    heartbeat_at   timestamptz NOT NULL DEFAULT now(),
    completed_at   timestamptz,
    error_message  text,
    CHECK (trials_done BETWEEN 0 AND trials_total),
    CHECK (replans_done BETWEEN 0 AND replans_total),
    CHECK ((status = 'running') = (completed_at IS NULL)),
    CHECK ((status = 'failed') = (error_message IS NOT NULL))
);

-- One row for each policy and trial. Missed lines are lines_due - lines_on_time.
CREATE TABLE sim_result (
    sim_run_id              uuid NOT NULL REFERENCES sim_run(id) ON DELETE CASCADE,
    policy_number           integer NOT NULL CHECK (policy_number >= 1),
    policy_name             text NOT NULL,
    trial                   integer NOT NULL CHECK (trial >= 1),
    lines_due               integer NOT NULL,
    lines_on_time           integer NOT NULL CHECK (lines_on_time >= 0),
    lines_late              integer NOT NULL CHECK (lines_late >= 0),
    lines_not_shipped       integer NOT NULL CHECK (lines_not_shipped >= 0),
    average_days_late       numeric(24, 6),
    max_days_late           integer,
    average_age_not_shipped numeric(24, 6),
    purchased_value_avg     numeric(24, 6) NOT NULL,
    purchased_value_max     numeric(24, 6) NOT NULL,
    assembly_value_avg      numeric(24, 6) NOT NULL,
    assembly_value_max      numeric(24, 6) NOT NULL,
    finished_value_avg      numeric(24, 6) NOT NULL,
    finished_value_max      numeric(24, 6) NOT NULL,
    stock_value_avg         numeric(24, 6) NOT NULL,
    stock_value_max         numeric(24, 6) NOT NULL,
    wip_value_avg           numeric(24, 6) NOT NULL,
    wip_value_max           numeric(24, 6) NOT NULL,
    transit_value_avg       numeric(24, 6) NOT NULL,
    transit_value_max       numeric(24, 6) NOT NULL,
    processing_value_avg    numeric(24, 6) NOT NULL,
    processing_value_max    numeric(24, 6) NOT NULL,
    setup_hours             numeric(24, 6) NOT NULL,
    run_hours               numeric(24, 6) NOT NULL,
    stop_hours              numeric(24, 6) NOT NULL,
    -- [{work_center_id, setup_hours, run_hours, stop_hours, open_hours, load_pct}]
    work_centers            jsonb NOT NULL CHECK (jsonb_typeof(work_centers) = 'array'),
    output_standard_cost    numeric(24, 6) NOT NULL,
    job_cost_at_standard    numeric(24, 6) NOT NULL,
    -- These five explain job_cost_at_standard - output_standard_cost.
    cause_lot_size          numeric(24, 6) NOT NULL,
    cause_run_time          numeric(24, 6) NOT NULL,
    cause_material          numeric(24, 6) NOT NULL,
    cause_scrap             numeric(24, 6) NOT NULL,
    cause_source            numeric(24, 6) NOT NULL,
    -- Units bought or received by transfer. It is not part of the five.
    cause_source_received   numeric(24, 6) NOT NULL,
    -- Jobs without good units. They are already in job_cost_at_standard and in the five.
    loss_value              numeric(24, 6) NOT NULL,
    PRIMARY KEY (sim_run_id, policy_number, trial),
    CHECK (lines_on_time + lines_late + lines_not_shipped = lines_due),
    CHECK ((lines_late > 0) = (average_days_late IS NOT NULL)),
    CHECK ((lines_late > 0) = (max_days_late IS NOT NULL)),
    CHECK ((lines_not_shipped > 0) = (average_age_not_shipped IS NOT NULL))
);

-- Over all trials of a policy. standard_cost, run_cost and cost_difference are for one unit.
-- The six cause columns are totals and add up to units * cost_difference, except for rounding.
CREATE TABLE sim_item_cost (
    sim_run_id       uuid NOT NULL REFERENCES sim_run(id) ON DELETE CASCADE,
    policy_number    integer NOT NULL CHECK (policy_number >= 1),
    policy_name      text NOT NULL,
    item_id          uuid NOT NULL REFERENCES item(id),
    site_location_id uuid NOT NULL,
    units            numeric(24, 6) NOT NULL CHECK (units >= 0),
    standard_cost    numeric(24, 6) NOT NULL,
    run_cost         numeric(24, 6),
    cost_difference  numeric(24, 6) GENERATED ALWAYS AS (run_cost - standard_cost) STORED,
    cause_lot_size   numeric(24, 6) NOT NULL,
    cause_run_time   numeric(24, 6) NOT NULL,
    cause_material   numeric(24, 6) NOT NULL,
    cause_scrap      numeric(24, 6) NOT NULL,
    cause_source     numeric(24, 6) NOT NULL,
    cause_parts_cost numeric(24, 6) NOT NULL,
    PRIMARY KEY (sim_run_id, policy_number, item_id, site_location_id),
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
    CHECK ((units = 0) = (run_cost IS NULL))
);

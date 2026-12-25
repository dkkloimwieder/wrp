-- Values of a simulation for charts. Each array has one element for each trial, in
-- the order of the trials. So a reader can calculate every statistic from the trials.

-- A condition is one entry of the world outside of a policy, for example a slower
-- supplier. Each policy runs in each condition. Old runs have one condition with the
-- stored data. The defaults only fill their rows: a writer must give both columns,
-- because jsonb_populate_recordset gives NULL for a missing key. A policy that failed in
-- a condition has no rows for it.
ALTER TABLE sim_result
    ADD COLUMN condition_number integer NOT NULL DEFAULT 1 CHECK (condition_number >= 1),
    ADD COLUMN condition_name text NOT NULL DEFAULT 'stored data',
    DROP CONSTRAINT sim_result_pkey,
    ADD PRIMARY KEY (sim_run_id, policy_number, condition_number, trial),
    -- Days after the counted days in which a trial waited for its open sales lines.
    -- NULL for a run that ended with its counted days.
    ADD COLUMN extra_days integer CHECK (extra_days >= 0);
ALTER TABLE sim_item_cost
    ADD COLUMN condition_number integer NOT NULL DEFAULT 1 CHECK (condition_number >= 1),
    ADD COLUMN condition_name text NOT NULL DEFAULT 'stored data',
    DROP CONSTRAINT sim_item_cost_pkey,
    ADD PRIMARY KEY (sim_run_id, policy_number, condition_number, item_id, site_location_id);

-- One row for each policy, condition and counted day. A value is the average over all seconds
-- of the day at standard cost.
CREATE TABLE sim_daily (
    sim_run_id       uuid NOT NULL REFERENCES sim_run(id) ON DELETE CASCADE,
    policy_number    integer NOT NULL CHECK (policy_number >= 1),
    condition_number integer NOT NULL CHECK (condition_number >= 1),
    day              date NOT NULL,
    -- Length of the local day. It differs from 86400 when the clock changes.
    seconds          integer NOT NULL CHECK (seconds > 0),
    purchased_value  numeric(24, 6)[] NOT NULL,
    assembly_value   numeric(24, 6)[] NOT NULL,
    finished_value   numeric(24, 6)[] NOT NULL,
    stock_value      numeric(24, 6)[] NOT NULL,
    wip_value        numeric(24, 6)[] NOT NULL,
    transit_value    numeric(24, 6)[] NOT NULL,
    processing_value numeric(24, 6)[] NOT NULL,
    -- Sales lines that were due and not shipped at the end of the day.
    open_late_lines  integer[] NOT NULL,
    PRIMARY KEY (sim_run_id, policy_number, condition_number, day),
    CONSTRAINT sim_daily_trials_ck CHECK (
        cardinality(purchased_value) >= 1
        AND cardinality(assembly_value) = cardinality(purchased_value)
        AND cardinality(finished_value) = cardinality(purchased_value)
        AND cardinality(stock_value) = cardinality(purchased_value)
        AND cardinality(wip_value) = cardinality(purchased_value)
        AND cardinality(transit_value) = cardinality(purchased_value)
        AND cardinality(processing_value) = cardinality(purchased_value)
        AND cardinality(open_late_lines) = cardinality(purchased_value)
    )
);

-- One row for each policy, condition, site and counted day. The stock value is the average of
-- the day at standard cost. The other values are sums over the jobs and the sales of the site
-- that ended on this day.
CREATE TABLE sim_site_daily (
    sim_run_id           uuid NOT NULL REFERENCES sim_run(id) ON DELETE CASCADE,
    policy_number        integer NOT NULL CHECK (policy_number >= 1),
    condition_number     integer NOT NULL CHECK (condition_number >= 1),
    site_location_id     uuid NOT NULL,
    day                  date NOT NULL,
    -- Length of the local day, as in sim_daily.
    seconds              integer NOT NULL CHECK (seconds > 0),
    stock_value          numeric(24, 6)[] NOT NULL,
    -- The same values as the columns of sim_result with these names.
    output_standard_cost numeric(24, 6)[] NOT NULL,
    job_cost_at_standard numeric(24, 6)[] NOT NULL,
    cause_scrap          numeric(24, 6)[] NOT NULL,
    -- Goods that sales shipped on this day, at standard cost.
    shipped_value        numeric(24, 6)[] NOT NULL,
    PRIMARY KEY (sim_run_id, policy_number, condition_number, site_location_id, day),
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
    CONSTRAINT sim_site_daily_trials_ck CHECK (
        cardinality(stock_value) >= 1
        AND cardinality(output_standard_cost) = cardinality(stock_value)
        AND cardinality(job_cost_at_standard) = cardinality(stock_value)
        AND cardinality(cause_scrap) = cardinality(stock_value)
        AND cardinality(shipped_value) = cardinality(stock_value)
    )
);

-- One row for each policy, condition and sales line with a need date in the counted days.
-- There is no foreign key to sales data, so a planner can delete it after the run.
CREATE TABLE sim_line_result (
    sim_run_id          uuid NOT NULL REFERENCES sim_run(id) ON DELETE CASCADE,
    policy_number       integer NOT NULL CHECK (policy_number >= 1),
    condition_number    integer NOT NULL CHECK (condition_number >= 1),
    sales_order_line_id uuid NOT NULL,
    sales_order_id      uuid NOT NULL,
    customer_id         uuid NOT NULL,
    item_id             uuid NOT NULL REFERENCES item(id),
    site_location_id    uuid NOT NULL,
    need_date           date NOT NULL,
    quantity            numeric(24, 6) NOT NULL,
    -- Of one unit, not rounded, as in sim_item_stock. NULL if the item has no source at the site.
    standard_cost       numeric,
    -- Calendar days late, 0 if the line was on time. A NULL element was not shipped.
    days_late           smallint[] NOT NULL,
    -- Days past the need date at the end of the run. A NULL element was shipped.
    open_days           smallint[] NOT NULL,
    PRIMARY KEY (sim_run_id, policy_number, condition_number, sales_order_line_id),
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
    CONSTRAINT sim_line_result_trials_ck CHECK (
        cardinality(days_late) >= 1 AND cardinality(open_days) = cardinality(days_late)
    )
);

-- One row for each policy, condition, recorded item, site and calendar week.
CREATE TABLE sim_item_stock (
    sim_run_id       uuid NOT NULL REFERENCES sim_run(id) ON DELETE CASCADE,
    policy_number    integer NOT NULL CHECK (policy_number >= 1),
    condition_number integer NOT NULL CHECK (condition_number >= 1),
    item_id          uuid NOT NULL REFERENCES item(id),
    site_location_id uuid NOT NULL,
    -- The Monday of the week.
    week             date NOT NULL CHECK (extract(isodow FROM week) = 1),
    -- Counted seconds of the week. The first and the last week can be shorter.
    seconds          integer NOT NULL CHECK (seconds > 0),
    -- Not rounded, so quantity * standard_cost agrees with the stock value.
    standard_cost    numeric NOT NULL,
    -- Average usable units in all demand pools.
    quantity         numeric(24, 6)[] NOT NULL,
    -- Seconds of the week in which no unit was usable.
    empty_seconds    integer[] NOT NULL,
    PRIMARY KEY (sim_run_id, policy_number, condition_number, item_id, site_location_id, week),
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
    CONSTRAINT sim_item_stock_trials_ck CHECK (
        cardinality(quantity) >= 1 AND cardinality(empty_seconds) = cardinality(quantity)
    )
);

-- A run writes its results once, before it ends. Only the delete of the run removes them.
CREATE FUNCTION guard_sim_output() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    run_id uuid;
    run_status text;
BEGIN
    IF TG_OP = 'INSERT' THEN
        -- Lock each run once in ID order. FOR SHARE blocks its end.
        FOR run_id IN SELECT DISTINCT sim_run_id FROM inserted ORDER BY sim_run_id LOOP
            SELECT status INTO run_status FROM sim_run WHERE id = run_id FOR SHARE;
            IF run_status IS DISTINCT FROM 'running' THEN
                RAISE EXCEPTION 'Cannot INSERT % for the % run %', TG_TABLE_NAME,
                                coalesce(run_status, 'missing'), run_id
                    USING ERRCODE = 'SM001', CONSTRAINT = 'sim_output_run_running';
            END IF;
        END LOOP;
        RETURN NULL;
    END IF;
    -- The delete of a run removes the run before its results.
    IF TG_OP = 'DELETE' AND NOT EXISTS (SELECT FROM sim_run WHERE id = OLD.sim_run_id) THEN
        RETURN OLD;
    END IF;
    RAISE EXCEPTION 'Cannot % % of run %', TG_OP, TG_TABLE_NAME, OLD.sim_run_id
        USING ERRCODE = 'SM001', CONSTRAINT = 'sim_output_write_once';
END;
$$;

-- The state of a run protects its results, and its settings have the names of the policies.
CREATE FUNCTION guard_sim_run_update() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
DECLARE
    permitted record;
BEGIN
    permitted := OLD;
    IF OLD.status = 'running' THEN
        -- A run keeps what its start stored. Everything else describes its progress and end.
        permitted := NEW;
        permitted.id := OLD.id;
        permitted.engine_version := OLD.engine_version;
        permitted.settings := OLD.settings;
        permitted.trials_total := OLD.trials_total;
        permitted.replans_total := OLD.replans_total;
        permitted.started_at := OLD.started_at;
        -- A stored request to cancel stays. It decides the end of the run.
        permitted.cancel_requested_at :=
            coalesce(OLD.cancel_requested_at, NEW.cancel_requested_at);
    END IF;
    IF NEW IS NOT DISTINCT FROM permitted THEN
        RETURN NEW;
    END IF;
    RAISE EXCEPTION 'Invalid update to simulation run % (% to %)', OLD.id, OLD.status, NEW.status
        USING ERRCODE = 'SM002', CONSTRAINT = 'sim_run_transition';
END;
$$;

CREATE TRIGGER sim_run_update_guard
    BEFORE UPDATE ON sim_run
    FOR EACH ROW WHEN (OLD.* IS DISTINCT FROM NEW.*)
    EXECUTE FUNCTION guard_sim_run_update();

DO $$
DECLARE
    result_table text;
BEGIN
    EXECUTE format(
        'ALTER FUNCTION %1$I.guard_sim_output() SET search_path = pg_catalog, %1$I, pg_temp',
        current_schema()
    );
    FOREACH result_table IN ARRAY ARRAY[
        'sim_result', 'sim_item_cost', 'sim_daily', 'sim_site_daily', 'sim_line_result',
        'sim_item_stock'
    ] LOOP
        EXECUTE format(
            'CREATE TRIGGER %1$I BEFORE UPDATE OR DELETE ON %2$I
             FOR EACH ROW EXECUTE FUNCTION guard_sim_output()',
            result_table || '_write_guard', result_table
        );
        EXECUTE format(
            'CREATE TRIGGER %1$I AFTER INSERT ON %2$I REFERENCING NEW TABLE AS inserted
             FOR EACH STATEMENT EXECUTE FUNCTION guard_sim_output()',
            result_table || '_insert_guard', result_table
        );
    END LOOP;
END;
$$;

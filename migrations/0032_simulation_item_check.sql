-- Holding cost and the values of a simulation that show which items and work centers need a check.

-- Percent of the stock value for one year. The 20 is a placeholder of the owner. MRP does not
-- read it. A simulation stores the value that it used in its settings.
ALTER TABLE system_setting
    ADD COLUMN holding_cost_pct numeric NOT NULL DEFAULT 20
        CHECK (holding_cost_pct BETWEEN 0 AND 1000 AND scale(holding_cost_pct) <= 6);

-- One row for each policy, condition, item and site with stock, an order or a wait. All values
-- are over all trials. A reader calculates the money, the percents and the problems from them.
CREATE TABLE sim_item_check (
    sim_run_id          uuid NOT NULL REFERENCES sim_run(id) ON DELETE CASCADE,
    policy_number       integer NOT NULL CHECK (policy_number >= 1),
    condition_number    integer NOT NULL CHECK (condition_number >= 1),
    item_id             uuid NOT NULL REFERENCES item(id),
    site_location_id    uuid NOT NULL,
    made                boolean NOT NULL,
    -- Of one unit, not rounded, as in sim_item_daily.
    standard_cost       numeric NOT NULL,
    -- Mean of the average usable stock of each trial.
    stock_qty           numeric(24, 6) NOT NULL,
    -- The lowest stock of the counted days in each trial, then the value at 10 percent.
    untouched_qty       numeric(24, 6) NOT NULL,
    -- All other numbers are sums of the trials.
    waiting_days        integer NOT NULL CHECK (waiting_days >= 0),
    orders              integer NOT NULL CHECK (orders >= 0),
    order_qty           numeric(24, 6) NOT NULL,
    setup_seconds       bigint NOT NULL CHECK (setup_seconds >= 0),
    setup_cost          numeric(24, 6) NOT NULL,
    late_deliveries     integer NOT NULL,
    delaying_deliveries integer NOT NULL,
    -- Units with a receipt in the next 28 days, in each plan and changed in the plan after it.
    planned_qty         numeric(24, 6) NOT NULL,
    changed_qty         numeric(24, 6) NOT NULL,
    PRIMARY KEY (sim_run_id, policy_number, condition_number, item_id, site_location_id),
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
    CONSTRAINT sim_item_check_deliveries_ck CHECK (
        delaying_deliveries BETWEEN 0 AND late_deliveries
    )
);

-- One row for each policy, condition, work center and calendar week with a wait or a stop.
-- The open, setup and run seconds of the week are in sim_center_daily. Each array has one
-- element for each trial.
CREATE TABLE sim_center_week (
    sim_run_id        uuid NOT NULL REFERENCES sim_run(id) ON DELETE CASCADE,
    policy_number     integer NOT NULL CHECK (policy_number >= 1),
    condition_number  integer NOT NULL CHECK (condition_number >= 1),
    -- There is no foreign key to the work center, as in sim_center_daily.
    work_center_id    uuid NOT NULL,
    -- The Monday of the week.
    week              date NOT NULL CHECK (extract(isodow FROM week) = 1),
    -- Open seconds in which ready work waited while its station was busy or stopped, summed
    -- over the waiting operations.
    waiting_seconds   bigint[] NOT NULL,
    stop_open_seconds bigint[] NOT NULL,
    PRIMARY KEY (sim_run_id, policy_number, condition_number, work_center_id, week),
    CONSTRAINT sim_center_week_trials_ck CHECK (
        cardinality(waiting_seconds) >= 1
        AND cardinality(stop_open_seconds) = cardinality(waiting_seconds)
    )
);

CREATE TRIGGER sim_item_check_write_guard
    BEFORE UPDATE OR DELETE ON sim_item_check
    FOR EACH ROW EXECUTE FUNCTION guard_sim_output();
CREATE TRIGGER sim_item_check_insert_guard
    AFTER INSERT ON sim_item_check REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_sim_output();
CREATE TRIGGER sim_center_week_write_guard
    BEFORE UPDATE OR DELETE ON sim_center_week
    FOR EACH ROW EXECUTE FUNCTION guard_sim_output();
CREATE TRIGGER sim_center_week_insert_guard
    AFTER INSERT ON sim_center_week REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_sim_output();

CREATE TABLE sim_plan_change (
    sim_run_id uuid NOT NULL,
    policy_number integer NOT NULL,
    condition_number integer NOT NULL,
    item_id uuid NOT NULL,
    site_location_id uuid NOT NULL,
    first_day date NOT NULL,
    -- All trials of the first day, then all trials of the next day.
    changed_qty numeric[] NOT NULL,
    planned_qty numeric[] NOT NULL,
    CHECK (cardinality(changed_qty)>0 AND cardinality(changed_qty)=cardinality(planned_qty)),
    PRIMARY KEY (sim_run_id, policy_number, condition_number, item_id, site_location_id),
    FOREIGN KEY (sim_run_id, policy_number, condition_number) REFERENCES sim_case ON DELETE CASCADE
);
CREATE TRIGGER sim_plan_change_write_guard BEFORE UPDATE OR DELETE ON sim_plan_change
    FOR EACH ROW EXECUTE FUNCTION guard_sim_output();
CREATE TRIGGER sim_plan_change_insert_guard AFTER INSERT ON sim_plan_change
    REFERENCING NEW TABLE AS inserted FOR EACH STATEMENT EXECUTE FUNCTION guard_sim_output();

CREATE TABLE sim_item_supply_day (
    sim_run_id uuid NOT NULL,
    policy_number integer NOT NULL,
    condition_number integer NOT NULL,
    item_id uuid NOT NULL,
    site_location_id uuid NOT NULL,
    day date NOT NULL,
    order_type text NOT NULL CHECK (order_type IN ('make','buy','transfer')),
    trial smallint NOT NULL CHECK (trial>0),
    quantity numeric NOT NULL CHECK (quantity>=0),
    standard_cost numeric NOT NULL,
    cost_difference numeric NOT NULL,
    actual_value numeric NOT NULL,
    PRIMARY KEY (sim_run_id, policy_number, condition_number, item_id, site_location_id, day, order_type, trial),
    FOREIGN KEY (sim_run_id, policy_number, condition_number) REFERENCES sim_case ON DELETE CASCADE
);
CREATE TRIGGER sim_item_supply_day_write_guard BEFORE UPDATE OR DELETE ON sim_item_supply_day
    FOR EACH ROW EXECUTE FUNCTION guard_sim_output();
CREATE TRIGGER sim_item_supply_day_insert_guard AFTER INSERT ON sim_item_supply_day
    REFERENCING NEW TABLE AS inserted FOR EACH STATEMENT EXECUTE FUNCTION guard_sim_output();

CREATE OR REPLACE FUNCTION clean_metric_facts() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM sim_plan_change WHERE sim_run_id = NEW.id;
    DELETE FROM sim_item_supply_day WHERE sim_run_id = NEW.id;
    DELETE FROM sim_order_period WHERE sim_run_id = NEW.id;
    DELETE FROM sim_item_order_day WHERE sim_run_id = NEW.id;
    DELETE FROM sim_line_reason WHERE sim_run_id = NEW.id;
    DELETE FROM sim_center_detail WHERE sim_run_id = NEW.id;
    DELETE FROM sim_purchase_day WHERE sim_run_id = NEW.id;
    DELETE FROM sim_site_cost_day WHERE sim_run_id = NEW.id;
    DELETE FROM sim_sales_release WHERE sim_run_id = NEW.id;
    DELETE FROM sim_sales_release_owner WHERE sim_run_id = NEW.id;
    DELETE FROM sim_item_fact WHERE sim_run_id = NEW.id;
    DELETE FROM sim_center_fact WHERE sim_run_id = NEW.id;
    DELETE FROM sim_item_demand WHERE sim_run_id = NEW.id;
    DELETE FROM sim_shared_stop WHERE sim_run_id = NEW.id;
    DELETE FROM sim_case_recording WHERE sim_run_id = NEW.id;
    RETURN NULL;
END;
$$;
DO $$ BEGIN
    EXECUTE format('ALTER FUNCTION clean_metric_facts() SET search_path = pg_catalog, %I, pg_temp', current_schema());
END $$;

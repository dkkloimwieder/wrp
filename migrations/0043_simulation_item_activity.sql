CREATE TABLE sim_item_order_day (
    sim_run_id uuid NOT NULL,
    policy_number integer NOT NULL,
    condition_number integer NOT NULL,
    item_id uuid NOT NULL,
    site_location_id uuid NOT NULL,
    day date NOT NULL,
    order_type text NOT NULL CHECK (order_type IN ('make','buy','transfer')),
    orders integer[] NOT NULL,
    order_qty numeric[] NOT NULL,
    setup_s bigint[] NOT NULL,
    setup_cost numeric[] NOT NULL,
    reduced_orders integer[] NOT NULL,
    CHECK (cardinality(orders)>0 AND cardinality(orders)=cardinality(order_qty)
        AND cardinality(orders)=cardinality(setup_s) AND cardinality(orders)=cardinality(setup_cost)
        AND cardinality(orders)=cardinality(reduced_orders)),
    PRIMARY KEY (sim_run_id, policy_number, condition_number, item_id, site_location_id, day, order_type),
    FOREIGN KEY (sim_run_id, policy_number, condition_number) REFERENCES sim_case ON DELETE CASCADE
);
CREATE TRIGGER sim_item_order_day_write_guard BEFORE UPDATE OR DELETE ON sim_item_order_day
    FOR EACH ROW EXECUTE FUNCTION guard_sim_output();
CREATE TRIGGER sim_item_order_day_insert_guard AFTER INSERT ON sim_item_order_day
    REFERENCING NEW TABLE AS inserted FOR EACH STATEMENT EXECUTE FUNCTION guard_sim_output();

CREATE TABLE sim_order_period (
    sim_run_id uuid NOT NULL,
    policy_number integer NOT NULL,
    condition_number integer NOT NULL,
    trial smallint NOT NULL CHECK (trial > 0),
    order_number integer NOT NULL CHECK (order_number > 0),
    item_id uuid NOT NULL,
    site_location_id uuid NOT NULL,
    order_type text NOT NULL CHECK (order_type IN ('make','transfer')),
    first_date date NOT NULL,
    last_date date NOT NULL CHECK (last_date >= first_date),
    PRIMARY KEY (sim_run_id, policy_number, condition_number, trial, order_number),
    FOREIGN KEY (sim_run_id, policy_number, condition_number) REFERENCES sim_case ON DELETE CASCADE
);
CREATE TRIGGER sim_order_period_write_guard BEFORE UPDATE OR DELETE ON sim_order_period
    FOR EACH ROW EXECUTE FUNCTION guard_sim_output();
CREATE TRIGGER sim_order_period_insert_guard AFTER INSERT ON sim_order_period
    REFERENCING NEW TABLE AS inserted FOR EACH STATEMENT EXECUTE FUNCTION guard_sim_output();

CREATE OR REPLACE FUNCTION clean_metric_facts() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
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

CREATE TABLE sim_purchase_day (
    sim_run_id uuid NOT NULL,
    policy_number integer NOT NULL,
    condition_number integer NOT NULL,
    vendor_id uuid NOT NULL,
    day date NOT NULL,
    orders integer[] NOT NULL,
    deliveries integer[] NOT NULL,
    on_time integer[] NOT NULL,
    late_days integer[] NOT NULL,
    highest_late_days smallint[] NOT NULL,
    purchase_value numeric[] NOT NULL,
    price_difference numeric[] NOT NULL,
    CHECK (cardinality(orders)>0),
    CHECK (cardinality(deliveries) = cardinality(orders)),
    CHECK (cardinality(on_time) = cardinality(orders)),
    CHECK (cardinality(late_days) = cardinality(orders)),
    CHECK (cardinality(highest_late_days) = cardinality(orders)),
    CHECK (cardinality(purchase_value) = cardinality(orders)),
    CHECK (cardinality(price_difference) = cardinality(orders)),
    PRIMARY KEY (sim_run_id, policy_number, condition_number, vendor_id, day),
    FOREIGN KEY (sim_run_id, policy_number, condition_number) REFERENCES sim_case ON DELETE CASCADE
);

CREATE TRIGGER sim_purchase_day_write_guard BEFORE UPDATE OR DELETE ON sim_purchase_day
    FOR EACH ROW EXECUTE FUNCTION guard_sim_output();
CREATE TRIGGER sim_purchase_day_insert_guard AFTER INSERT ON sim_purchase_day
    REFERENCING NEW TABLE AS inserted FOR EACH STATEMENT EXECUTE FUNCTION guard_sim_output();

CREATE TABLE sim_site_cost_day (
    sim_run_id uuid NOT NULL,
    policy_number integer NOT NULL,
    condition_number integer NOT NULL,
    site_location_id uuid NOT NULL,
    day date NOT NULL,
    reason_lot_size numeric[] NOT NULL,
    reason_run_time numeric[] NOT NULL,
    reason_material numeric[] NOT NULL,
    reason_source numeric[] NOT NULL,
    scrapped_value numeric[] NOT NULL,
    loss_value numeric[] NOT NULL,
    CHECK (cardinality(reason_lot_size)>0),
    CHECK (cardinality(reason_run_time) = cardinality(reason_lot_size)),
    CHECK (cardinality(reason_material) = cardinality(reason_lot_size)),
    CHECK (cardinality(reason_source) = cardinality(reason_lot_size)),
    CHECK (cardinality(scrapped_value) = cardinality(reason_lot_size)),
    CHECK (cardinality(loss_value) = cardinality(reason_lot_size)),
    PRIMARY KEY (sim_run_id, policy_number, condition_number, site_location_id, day),
    FOREIGN KEY (sim_run_id, policy_number, condition_number) REFERENCES sim_case ON DELETE CASCADE
);

CREATE TRIGGER sim_site_cost_day_write_guard BEFORE UPDATE OR DELETE ON sim_site_cost_day
    FOR EACH ROW EXECUTE FUNCTION guard_sim_output();
CREATE TRIGGER sim_site_cost_day_insert_guard AFTER INSERT ON sim_site_cost_day
    REFERENCING NEW TABLE AS inserted FOR EACH STATEMENT EXECUTE FUNCTION guard_sim_output();

CREATE OR REPLACE FUNCTION clean_metric_facts() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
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

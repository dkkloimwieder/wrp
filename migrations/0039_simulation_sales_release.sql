-- The original line result supplies the owner unless the line has no result.
CREATE TABLE sim_sales_release_owner (
    sim_run_id uuid NOT NULL,
    policy_number integer NOT NULL CHECK (policy_number > 0),
    condition_number integer NOT NULL CHECK (condition_number > 0),
    sales_order_line_id uuid NOT NULL,
    sales_order_id uuid NOT NULL,
    customer_id uuid NOT NULL,
    item_id uuid NOT NULL,
    site_location_id uuid NOT NULL,
    standard_cost numeric CHECK (standard_cost >= 0 AND standard_cost < 'Infinity'),
    PRIMARY KEY (sim_run_id, policy_number, condition_number, sales_order_line_id),
    FOREIGN KEY (sim_run_id, policy_number, condition_number) REFERENCES sim_case ON DELETE CASCADE
);

CREATE TABLE sim_sales_release (
    sim_run_id uuid NOT NULL,
    policy_number integer NOT NULL CHECK (policy_number > 0),
    condition_number integer NOT NULL CHECK (condition_number > 0),
    sales_order_line_id uuid NOT NULL,
    release_number integer NOT NULL CHECK (release_number > 0),
    need_date date NOT NULL,
    quantity numeric NOT NULL CHECK (quantity > 0 AND quantity < 'Infinity'),
    shipment_days smallint[] NOT NULL,
    overdue_until_days smallint[] NOT NULL,
    PRIMARY KEY (sim_run_id, policy_number, condition_number, sales_order_line_id, release_number),
    FOREIGN KEY (sim_run_id, policy_number, condition_number) REFERENCES sim_case ON DELETE CASCADE,
    CHECK (cardinality(shipment_days) > 0 AND array_ndims(shipment_days) = 1
        AND array_lower(shipment_days,1) = 1 AND 0 <= ALL(shipment_days)
        AND array_dims(overdue_until_days) = array_dims(shipment_days)
        AND cardinality(overdue_until_days) = cardinality(shipment_days)
        AND 0 <= ALL(overdue_until_days) AND array_position(overdue_until_days,NULL) IS NULL)
);

DO $$
DECLARE t text;
BEGIN
    FOREACH t IN ARRAY ARRAY['sim_sales_release','sim_sales_release_owner'] LOOP
        EXECUTE format('CREATE TRIGGER %I BEFORE UPDATE OR DELETE ON %I
            FOR EACH ROW EXECUTE FUNCTION guard_sim_output()', t || '_write_guard', t);
        EXECUTE format('CREATE TRIGGER %I AFTER INSERT ON %I REFERENCING NEW TABLE AS inserted
            FOR EACH STATEMENT EXECUTE FUNCTION guard_sim_output()', t || '_insert_guard', t);
    END LOOP;
END;
$$;

CREATE OR REPLACE FUNCTION clean_metric_facts() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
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

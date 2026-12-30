CREATE TABLE sim_line_reason (
    sim_run_id uuid NOT NULL,
    policy_number integer NOT NULL,
    condition_number integer NOT NULL,
    sales_order_line_id uuid NOT NULL,
    reason text NOT NULL CHECK (reason IN ('late_delivery','late_transfer','station_wait',
        'stop','slow_work','no_free_hours','started_too_late')),
    trial smallint NOT NULL CHECK (trial > 0),
    late_days_millionths bigint NOT NULL CHECK (late_days_millionths > 0),
    PRIMARY KEY (sim_run_id, policy_number, condition_number, sales_order_line_id, reason, trial),
    FOREIGN KEY (sim_run_id, policy_number, condition_number) REFERENCES sim_case ON DELETE CASCADE
);
CREATE TRIGGER sim_line_reason_write_guard BEFORE UPDATE OR DELETE ON sim_line_reason
    FOR EACH ROW EXECUTE FUNCTION guard_sim_output();
CREATE TRIGGER sim_line_reason_insert_guard AFTER INSERT ON sim_line_reason
    REFERENCING NEW TABLE AS inserted FOR EACH STATEMENT EXECUTE FUNCTION guard_sim_output();

CREATE OR REPLACE FUNCTION clean_metric_facts() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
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

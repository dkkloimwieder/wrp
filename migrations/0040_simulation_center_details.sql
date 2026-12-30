-- Same order as sim_center_daily. All trials of one day precede the next day.
CREATE TABLE sim_center_detail (
    sim_run_id uuid NOT NULL,
    policy_number integer NOT NULL,
    condition_number integer NOT NULL,
    work_center_id uuid NOT NULL,
    gap_s bigint[] NOT NULL,
    waiting_s bigint[] NOT NULL,
    stop_open_s bigint[] NOT NULL,
    stop_open_once_s bigint[] NOT NULL,
    CHECK (cardinality(gap_s)>0),
    CHECK (cardinality(waiting_s) = cardinality(gap_s)),
    CHECK (cardinality(stop_open_s) = cardinality(gap_s)),
    CHECK (cardinality(stop_open_once_s) = cardinality(gap_s)),
    PRIMARY KEY (sim_run_id, policy_number, condition_number, work_center_id),
    FOREIGN KEY (sim_run_id, policy_number, condition_number) REFERENCES sim_case ON DELETE CASCADE
);

CREATE TRIGGER sim_center_detail_write_guard BEFORE UPDATE OR DELETE ON sim_center_detail
    FOR EACH ROW EXECUTE FUNCTION guard_sim_output();
CREATE TRIGGER sim_center_detail_insert_guard AFTER INSERT ON sim_center_detail
    REFERENCING NEW TABLE AS inserted FOR EACH STATEMENT EXECUTE FUNCTION guard_sim_output();

CREATE OR REPLACE FUNCTION clean_metric_facts() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM sim_center_detail WHERE sim_run_id = NEW.id;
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

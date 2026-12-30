ALTER TABLE sim_run ADD COLUMN recorded_metric_facts text[];

-- Keep the original case and its serialized result unchanged. Every run has
-- case (1,1), even when that case failed. It owns the shared snapshot.
CREATE TABLE sim_case_recording (
    sim_run_id uuid NOT NULL,
    policy_number integer NOT NULL CHECK (policy_number > 0),
    condition_number integer NOT NULL CHECK (condition_number > 0),
    recorded_metrics text[] NOT NULL,
    PRIMARY KEY (sim_run_id, policy_number, condition_number),
    FOREIGN KEY (sim_run_id, policy_number, condition_number)
        REFERENCES sim_case ON DELETE CASCADE
);

CREATE TABLE sim_item_fact (
    sim_run_id uuid NOT NULL,
    item_id uuid NOT NULL,
    site_location_id uuid NOT NULL,
    item_type text CHECK (item_type IN ('finished','assembly','purchased')),
    base_unit_id uuid NOT NULL,
    base_unit_code text NOT NULL,
    base_unit_symbol text,
    PRIMARY KEY (sim_run_id, item_id, site_location_id)
);

CREATE TABLE sim_center_fact (
    sim_run_id uuid NOT NULL,
    work_center_id uuid NOT NULL,
    hourly_rate numeric NOT NULL CHECK (hourly_rate >= 0 AND hourly_rate < 'Infinity'),
    PRIMARY KEY (sim_run_id, work_center_id)
);

CREATE TABLE sim_item_demand (
    sim_run_id uuid NOT NULL,
    condition_number integer NOT NULL CHECK (condition_number > 0),
    item_id uuid NOT NULL,
    site_location_id uuid NOT NULL,
    demand_qty numeric NOT NULL CHECK (demand_qty > 0 AND demand_qty < 'Infinity'),
    PRIMARY KEY (sim_run_id, condition_number, item_id, site_location_id)
);

CREATE TABLE sim_shared_stop (
    sim_run_id uuid NOT NULL,
    policy_number integer NOT NULL CHECK (policy_number > 0),
    condition_number integer NOT NULL CHECK (condition_number > 0),
    work_center_id uuid NOT NULL,
    week date NOT NULL,
    open_once_seconds bigint[] NOT NULL CHECK (cardinality(open_once_seconds)>0 AND 0 <= ALL(open_once_seconds) AND array_position(open_once_seconds,NULL) IS NULL),
    PRIMARY KEY(sim_run_id,policy_number,condition_number,work_center_id,week),
    FOREIGN KEY(sim_run_id,policy_number,condition_number) REFERENCES sim_case ON DELETE CASCADE
);

DO $$
DECLARE t text;
BEGIN
    FOREACH t IN ARRAY ARRAY['sim_item_fact','sim_center_fact','sim_item_demand','sim_case_recording','sim_shared_stop'] LOOP
        IF t NOT IN ('sim_case_recording','sim_shared_stop') THEN
            EXECUTE format('ALTER TABLE %I
                ADD owner_policy integer GENERATED ALWAYS AS (1) STORED,
                ADD owner_condition integer GENERATED ALWAYS AS (1) STORED,
                ADD FOREIGN KEY (sim_run_id,owner_policy,owner_condition)
                    REFERENCES sim_case ON DELETE CASCADE', t);
        END IF;
        EXECUTE format('CREATE TRIGGER %I BEFORE UPDATE OR DELETE ON %I
            FOR EACH ROW EXECUTE FUNCTION guard_sim_output()', t || '_write_guard', t);
        EXECUTE format('CREATE TRIGGER %I AFTER INSERT ON %I REFERENCING NEW TABLE AS inserted
            FOR EACH STATEMENT EXECUTE FUNCTION guard_sim_output()', t || '_insert_guard', t);
    END LOOP;
END;
$$;

-- Delete the children at the same trigger depth as the original results.
CREATE FUNCTION clean_metric_facts() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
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
CREATE TRIGGER clean_metric_facts AFTER UPDATE OF status ON sim_run
    FOR EACH ROW WHEN (OLD.status = 'running' AND NEW.status IN ('failed','canceled'))
    EXECUTE FUNCTION clean_metric_facts();

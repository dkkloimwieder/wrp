CREATE OR REPLACE FUNCTION guard_sim_output() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    run_id uuid;
    run_status text;
BEGIN
    IF TG_OP = 'INSERT' THEN
        -- Lock each run once in ID order. The end takes FOR UPDATE. Progress and cancel can continue.
        FOR run_id IN SELECT DISTINCT sim_run_id FROM inserted ORDER BY sim_run_id LOOP
            SELECT status INTO run_status FROM sim_run WHERE id = run_id FOR KEY SHARE;
            IF run_status IS DISTINCT FROM 'running' THEN
                RAISE EXCEPTION 'Cannot INSERT % for the % run %', TG_TABLE_NAME,
                                coalesce(run_status, 'missing'), run_id
                    USING ERRCODE = 'SM001', CONSTRAINT = 'sim_output_run_running';
            END IF;
        END LOOP;
        RETURN NULL;
    END IF;
    -- The delete of a run removes the run before its results.
    IF TG_OP = 'DELETE' AND (
        NOT EXISTS (SELECT FROM sim_run WHERE id = OLD.sim_run_id)
        OR (pg_trigger_depth() = 2 AND EXISTS (
            SELECT FROM sim_run WHERE id = OLD.sim_run_id AND status IN ('failed', 'canceled')
        ))
    ) THEN
        RETURN OLD;
    END IF;
    RAISE EXCEPTION 'Cannot % % of run %', TG_OP, TG_TABLE_NAME, OLD.sim_run_id
        USING ERRCODE = 'SM001', CONSTRAINT = 'sim_output_write_once';
END;
$$;

-- Clean in the same transaction that ends the run, including recovery.
CREATE FUNCTION clean_sim_results() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    result_table regclass;
BEGIN
    FOR result_table IN
        SELECT DISTINCT conrelid::regclass FROM pg_constraint
        WHERE confrelid = TG_RELID AND contype = 'f' ORDER BY 1
    LOOP
        EXECUTE format('DELETE FROM %s WHERE sim_run_id = $1', result_table) USING NEW.id;
    END LOOP;
    RETURN NULL;
END;
$$;

DO $$
BEGIN
    EXECUTE format(
        'ALTER FUNCTION %I.guard_sim_output() SET search_path = pg_catalog, %I, pg_temp',
        current_schema(), current_schema()
    );
END;
$$;

CREATE TRIGGER clean_sim_results AFTER UPDATE OF status ON sim_run
    FOR EACH ROW WHEN (OLD.status = 'running' AND NEW.status IN ('failed', 'canceled'))
    EXECUTE FUNCTION clean_sim_results();

-- A direct status change must also wait for case writers before cleanup.
CREATE FUNCTION lock_sim_end() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM id FROM sim_run WHERE id = OLD.id FOR UPDATE;
    RETURN NEW;
END;
$$;

CREATE TRIGGER lock_sim_end BEFORE UPDATE OF status ON sim_run
    FOR EACH ROW WHEN (OLD.status = 'running' AND NEW.status <> OLD.status)
    EXECUTE FUNCTION lock_sim_end();

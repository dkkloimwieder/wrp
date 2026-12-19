-- MRP sections 3.3 and 4.5. The output guards rely on a finished run
-- never becoming writable again. Migration 0003 checks the run kind.
CREATE FUNCTION guard_mrp_run_update() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
DECLARE
    superseded record;
BEGIN
    IF OLD.status = 'running' AND NEW.simulation = OLD.simulation THEN
        -- Extraction records snapshot metadata while the run is running.
        IF NEW.status = 'running' THEN
            RETURN NEW;
        END IF;
        -- Completion must retain the counters checked at publication.
        IF NEW.status IN ('published', 'completed', 'failed', 'stale')
           AND NEW.admission_seq = OLD.admission_seq
           AND NEW.base_acceptance_seq = OLD.base_acceptance_seq THEN
            RETURN NEW;
        END IF;
    ELSIF OLD.status = 'published' THEN
        -- Supersession changes only the status of the original ledger row.
        superseded := OLD;
        superseded.status := 'superseded';
        IF NEW IS NOT DISTINCT FROM superseded THEN
            RETURN NEW;
        END IF;
    END IF;

    RAISE EXCEPTION 'Invalid update to MRP run % (% to %)', OLD.id, OLD.status, NEW.status
        USING ERRCODE = 'MR002', CONSTRAINT = 'mrp_run_transition';
END;
$$;

CREATE TRIGGER mrp_run_update_guard
    BEFORE UPDATE ON mrp_run
    FOR EACH ROW WHEN (OLD.* IS DISTINCT FROM NEW.*)
    EXECUTE FUNCTION guard_mrp_run_update();

-- Immediate foreign keys run before AFTER STATEMENT triggers. Defer the keys
-- that include mrp_run_id so a missing run still raises MR001 at INSERT time,
-- even when a requirement or peg also references a requirement in that run.
-- RESTRICT keeps checks on the parent immediate. In particular, a writer
-- cannot delete a published run and reuse its ID before commit.
ALTER TABLE mrp_planned_order
    DROP CONSTRAINT mrp_planned_order_mrp_run_id_fkey,
    ADD FOREIGN KEY (mrp_run_id) REFERENCES mrp_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT DEFERRABLE INITIALLY DEFERRED;
ALTER TABLE mrp_requirement
    DROP CONSTRAINT mrp_requirement_mrp_run_id_fkey,
    ADD FOREIGN KEY (mrp_run_id) REFERENCES mrp_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT DEFERRABLE INITIALLY DEFERRED,
    DROP CONSTRAINT mrp_requirement_mrp_run_id_parent_requirement_id_fkey,
    ADD FOREIGN KEY (mrp_run_id, parent_requirement_id) REFERENCES mrp_requirement(mrp_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT DEFERRABLE INITIALLY DEFERRED;
ALTER TABLE mrp_pegging
    DROP CONSTRAINT mrp_pegging_mrp_run_id_fkey,
    ADD FOREIGN KEY (mrp_run_id) REFERENCES mrp_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT DEFERRABLE INITIALLY DEFERRED,
    DROP CONSTRAINT mrp_pegging_mrp_run_id_requirement_id_fkey,
    ADD FOREIGN KEY (mrp_run_id, requirement_id) REFERENCES mrp_requirement(mrp_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT DEFERRABLE INITIALLY DEFERRED;
ALTER TABLE mrp_action_message
    DROP CONSTRAINT mrp_action_message_mrp_run_id_fkey,
    ADD FOREIGN KEY (mrp_run_id) REFERENCES mrp_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT DEFERRABLE INITIALLY DEFERRED;

CREATE FUNCTION guard_mrp_output_insert() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    run_id uuid;
    run_status text;
BEGIN
    -- Lock each run once in ID order. FOR SHARE blocks a concurrent status
    -- update until commit and sees the new status if the update won the race.
    FOR run_id IN SELECT DISTINCT mrp_run_id FROM inserted ORDER BY mrp_run_id
    LOOP
        SELECT status INTO run_status FROM mrp_run WHERE id = run_id FOR SHARE;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'Cannot % % for a missing run', TG_OP, TG_TABLE_NAME
                USING ERRCODE = 'MR001', CONSTRAINT = 'mrp_output_run_running';
        END IF;
        IF run_status <> 'running' THEN
            RAISE EXCEPTION 'Cannot % % for a % run', TG_OP, TG_TABLE_NAME, run_status
                USING ERRCODE = 'MR001', CONSTRAINT = 'mrp_output_run_running';
        END IF;
    END LOOP;
    RETURN NULL;
END;
$$;

-- As in 0002, resolve mrp_run in the installation schema before pg_temp.
DO $$
BEGIN
    EXECUTE format(
        'ALTER FUNCTION %1$I.guard_mrp_output_insert() SET search_path = pg_catalog, %1$I, pg_temp',
        current_schema()
    );
END;
$$;

CREATE OR REPLACE TRIGGER mrp_planned_order_write_guard
    BEFORE UPDATE OR DELETE ON mrp_planned_order
    FOR EACH ROW EXECUTE FUNCTION guard_mrp_output();
CREATE TRIGGER mrp_planned_order_insert_guard
    AFTER INSERT ON mrp_planned_order REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_mrp_output_insert();

CREATE OR REPLACE TRIGGER mrp_requirement_write_guard
    BEFORE UPDATE OR DELETE ON mrp_requirement
    FOR EACH ROW EXECUTE FUNCTION guard_mrp_output();
CREATE TRIGGER mrp_requirement_insert_guard
    AFTER INSERT ON mrp_requirement REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_mrp_output_insert();

CREATE OR REPLACE TRIGGER mrp_pegging_write_guard
    BEFORE UPDATE OR DELETE ON mrp_pegging
    FOR EACH ROW EXECUTE FUNCTION guard_mrp_output();
CREATE TRIGGER mrp_pegging_insert_guard
    AFTER INSERT ON mrp_pegging REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_mrp_output_insert();

CREATE OR REPLACE TRIGGER mrp_action_message_write_guard
    BEFORE UPDATE OR DELETE ON mrp_action_message
    FOR EACH ROW EXECUTE FUNCTION guard_mrp_output();
CREATE TRIGGER mrp_action_message_insert_guard
    AFTER INSERT ON mrp_action_message REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_mrp_output_insert();

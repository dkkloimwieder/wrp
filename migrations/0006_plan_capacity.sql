ALTER TABLE system_setting
    ADD COLUMN plan_capacity boolean NOT NULL DEFAULT false,
    ADD COLUMN capacity_limit_pct numeric NOT NULL DEFAULT 90
        CHECK (capacity_limit_pct BETWEEN 1 AND 100);

ALTER TABLE work_center
    ADD COLUMN plan_capacity boolean NOT NULL DEFAULT true,
    ADD COLUMN capacity_limit_pct numeric CHECK (capacity_limit_pct BETWEEN 1 AND 100);

ALTER TABLE mrp_run ADD COLUMN plan_capacity boolean NOT NULL DEFAULT false;

ALTER TABLE mrp_action_message
    DROP CONSTRAINT mrp_action_message_action_type_check,
    ADD CONSTRAINT mrp_action_message_action_type_check CHECK (action_type IN (
        'shortage', 'late_component', 'past_due_release', 'engineering_hold',
        'blocked_allocation', 'dependency_cycle', 'reschedule_in', 'reschedule_out',
        'excess_within_horizon', 'cancel', 'decrease_qty',
        'review_displaced_receipt', 'expiring_stock', 'capacity_delay'
    ));

CREATE TABLE mrp_planned_order_load (
    mrp_run_id       uuid NOT NULL REFERENCES mrp_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    planned_order_id uuid NOT NULL,
    bom_operation_id uuid NOT NULL REFERENCES bom_operation(id),
    work_center_id   uuid NOT NULL REFERENCES work_center(id),
    load_date        date NOT NULL,
    load_s           bigint NOT NULL CHECK (load_s > 0),
    PRIMARY KEY (planned_order_id, bom_operation_id, load_date),
    FOREIGN KEY (mrp_run_id, planned_order_id) REFERENCES mrp_planned_order(mrp_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE
);
CREATE INDEX mrp_planned_order_load_run_idx ON mrp_planned_order_load (mrp_run_id, planned_order_id);

-- Like firm lines, these bookings survive the removal of their original run.
CREATE TABLE mrp_firm_planned_order_load (
    firm_planned_order_id uuid NOT NULL REFERENCES mrp_firm_planned_order(id) ON DELETE CASCADE,
    bom_operation_id      uuid NOT NULL REFERENCES bom_operation(id),
    work_center_id        uuid NOT NULL REFERENCES work_center(id),
    load_date             date NOT NULL,
    load_s                bigint NOT NULL CHECK (load_s > 0),
    PRIMARY KEY (firm_planned_order_id, bom_operation_id, load_date)
);

CREATE TABLE mrp_capacity_load (
    mrp_run_id     uuid NOT NULL REFERENCES mrp_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    work_center_id uuid NOT NULL REFERENCES work_center(id),
    load_date      date NOT NULL,
    capacity_s     bigint NOT NULL CHECK (capacity_s >= 0),
    existing_s     bigint NOT NULL CHECK (existing_s >= 0),
    load_s         bigint NOT NULL CHECK (load_s > 0),
    PRIMARY KEY (mrp_run_id, work_center_id, load_date),
    CHECK (load_s BETWEEN existing_s AND greatest(existing_s, capacity_s))
);

CREATE TRIGGER mrp_planned_order_load_write_guard
    BEFORE UPDATE OR DELETE ON mrp_planned_order_load
    FOR EACH ROW EXECUTE FUNCTION guard_mrp_output();
CREATE TRIGGER mrp_planned_order_load_insert_guard
    AFTER INSERT ON mrp_planned_order_load REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_mrp_output_insert();

CREATE TRIGGER mrp_capacity_load_write_guard
    BEFORE UPDATE OR DELETE ON mrp_capacity_load
    FOR EACH ROW EXECUTE FUNCTION guard_mrp_output();
CREATE TRIGGER mrp_capacity_load_insert_guard
    AFTER INSERT ON mrp_capacity_load REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_mrp_output_insert();

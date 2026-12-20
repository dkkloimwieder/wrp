CREATE TABLE sched_planning_control (
    singleton_key           boolean PRIMARY KEY DEFAULT true CHECK (singleton_key),
    authoritative_run_id    uuid, -- FK added after sched_run
    applied_run_id          uuid, -- FK added after sched_run
    next_admission_seq      bigint NOT NULL DEFAULT 0,
    published_admission_seq bigint NOT NULL DEFAULT 0
);

CREATE TABLE sched_site_policy (
    site_location_id      uuid PRIMARY KEY,
    receiving_cutoff_time time NOT NULL DEFAULT '00:00:00',
    freeze_window_seconds integer NOT NULL DEFAULT 0 CHECK (freeze_window_seconds >= 0),
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id)
);

-- Shifts use a wall clock end time or a fixed duration.
CREATE TABLE shift_calendar (
    id     uuid PRIMARY KEY,
    code   text NOT NULL UNIQUE,
    name   text NOT NULL,
    active boolean NOT NULL DEFAULT true
);

CREATE TABLE shift_calendar_window (
    id                uuid PRIMARY KEY,
    shift_calendar_id uuid NOT NULL REFERENCES shift_calendar(id),
    weekday           smallint NOT NULL CHECK (weekday BETWEEN 0 AND 6),
    start_time        time NOT NULL,
    end_time          time,
    duration_minutes  integer CHECK (duration_minutes BETWEEN 1 AND 1440),
    CHECK ((end_time IS NULL) <> (duration_minutes IS NULL))
);

CREATE TABLE shift_calendar_exception (
    id                uuid PRIMARY KEY,
    shift_calendar_id uuid NOT NULL REFERENCES shift_calendar(id),
    start_at          timestamptz NOT NULL,
    end_at            timestamptz NOT NULL,
    available         boolean NOT NULL, -- Downtime overrides overtime. Both override shifts.
    reason            text,
    CHECK (end_at > start_at)
);

CREATE TABLE sched_resource (
    id                uuid PRIMARY KEY,
    site_location_id  uuid NOT NULL,
    resource_type     text NOT NULL CHECK (resource_type IN ('work_center', 'equipment', 'operator', 'tooling', 'other')),
    work_center_id    uuid REFERENCES work_center(id),
    equipment_id      uuid REFERENCES equipment(id),
    employee_id       uuid REFERENCES employee(id),
    code              text NOT NULL,
    name              text NOT NULL,
    shift_calendar_id uuid NOT NULL REFERENCES shift_calendar(id),
    efficiency_factor numeric(7, 4) NOT NULL DEFAULT 1.0000 CHECK (efficiency_factor > 0),
    active            boolean NOT NULL DEFAULT true,
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
    UNIQUE (site_location_id, code),
    CHECK (
        (resource_type = 'work_center' AND work_center_id IS NOT NULL AND equipment_id IS NULL AND employee_id IS NULL) OR
        (resource_type = 'equipment'   AND equipment_id IS NOT NULL   AND work_center_id IS NULL AND employee_id IS NULL) OR
        (resource_type = 'operator'    AND employee_id IS NOT NULL    AND work_center_id IS NULL AND equipment_id IS NULL) OR
        (resource_type IN ('tooling', 'other') AND work_center_id IS NULL AND employee_id IS NULL)
    )
);
CREATE UNIQUE INDEX sched_resource_wc_uq  ON sched_resource (work_center_id) WHERE work_center_id IS NOT NULL;
CREATE UNIQUE INDEX sched_resource_eq_uq  ON sched_resource (equipment_id)   WHERE equipment_id IS NOT NULL;
CREATE UNIQUE INDEX sched_resource_emp_uq ON sched_resource (employee_id)    WHERE employee_id IS NOT NULL;

CREATE TABLE sched_resource_group (
    id               uuid PRIMARY KEY,
    site_location_id uuid NOT NULL,
    work_center_id   uuid REFERENCES work_center(id),
    code             text NOT NULL,
    name             text NOT NULL,
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
    UNIQUE (site_location_id, code)
);
CREATE UNIQUE INDEX sched_resource_group_wc_uq ON sched_resource_group (work_center_id) WHERE work_center_id IS NOT NULL;

CREATE TABLE sched_resource_group_member (
    group_id    uuid NOT NULL REFERENCES sched_resource_group(id),
    resource_id uuid NOT NULL REFERENCES sched_resource(id),
    PRIMARY KEY (group_id, resource_id)
);

CREATE TABLE sched_capability (
    id   uuid PRIMARY KEY,
    code text NOT NULL UNIQUE,
    name text NOT NULL
);

CREATE TABLE sched_resource_capability (
    id             uuid PRIMARY KEY,
    resource_id    uuid NOT NULL REFERENCES sched_resource(id),
    capability_id  uuid NOT NULL REFERENCES sched_capability(id),
    effective_from timestamptz,
    expires_at     timestamptz,
    CHECK (expires_at IS NULL OR effective_from IS NULL OR expires_at > effective_from)
);

CREATE TABLE sched_setup_family (
    id   uuid PRIMARY KEY,
    code text NOT NULL UNIQUE,
    name text NOT NULL
);

CREATE TABLE sched_setup_matrix (
    id                   uuid PRIMARY KEY,
    resource_id          uuid REFERENCES sched_resource(id),
    group_id             uuid REFERENCES sched_resource_group(id),
    from_type            text NOT NULL CHECK (from_type IN ('family', 'cold_start', 'any')),
    from_setup_family_id uuid REFERENCES sched_setup_family(id),
    to_setup_family_id   uuid NOT NULL REFERENCES sched_setup_family(id),
    setup_seconds        integer NOT NULL CHECK (setup_seconds >= 0),
    CHECK ((resource_id IS NULL) <> (group_id IS NULL)),
    CHECK ((from_type = 'family') = (from_setup_family_id IS NOT NULL)),
    UNIQUE NULLS NOT DISTINCT (resource_id, group_id, from_type, from_setup_family_id, to_setup_family_id)
);

-- Operation policies extend the base catalog.
CREATE TABLE sched_bom_operation_policy (
    bom_operation_id    uuid PRIMARY KEY REFERENCES bom_operation(id),
    setup_family_id     uuid REFERENCES sched_setup_family(id),
    fixed_run_seconds   integer CHECK (fixed_run_seconds IS NULL OR fixed_run_seconds >= 0),
    setup_interruptible boolean NOT NULL DEFAULT false,
    run_interruptible   boolean NOT NULL DEFAULT true,
    queue_seconds       integer NOT NULL DEFAULT 0 CHECK (queue_seconds >= 0),
    move_seconds        integer NOT NULL DEFAULT 0 CHECK (move_seconds >= 0),
    wait_seconds        integer NOT NULL DEFAULT 0 CHECK (wait_seconds >= 0)
);

CREATE TABLE sched_bom_operation_resource_req (
    id               uuid PRIMARY KEY,
    bom_operation_id uuid NOT NULL REFERENCES bom_operation(id),
    line_number      integer NOT NULL,
    resource_id      uuid REFERENCES sched_resource(id),
    group_id         uuid REFERENCES sched_resource_group(id),
    quantity         integer NOT NULL DEFAULT 1 CHECK (quantity >= 1),
    phase            text NOT NULL DEFAULT 'setup_and_run' CHECK (phase IN ('setup_only', 'run_only', 'setup_and_run')),
    continuity       text NOT NULL DEFAULT 'same_instance' CHECK (continuity IN ('same_instance', 'any_qualified_per_segment')),
    is_primary       boolean NOT NULL DEFAULT false,
    UNIQUE (bom_operation_id, line_number),
    CHECK ((resource_id IS NULL) <> (group_id IS NULL)),
    CHECK (NOT is_primary OR quantity = 1)
);
CREATE UNIQUE INDEX sched_bom_op_primary_uq
    ON sched_bom_operation_resource_req (bom_operation_id) WHERE is_primary;

CREATE TABLE sched_bom_operation_req_capability (
    req_id        uuid NOT NULL REFERENCES sched_bom_operation_resource_req(id),
    capability_id uuid NOT NULL REFERENCES sched_capability(id),
    PRIMARY KEY (req_id, capability_id)
);

CREATE TABLE sched_work_order_operation_policy (
    work_order_operation_id uuid PRIMARY KEY REFERENCES work_order_operation(id),
    setup_family_id         uuid REFERENCES sched_setup_family(id),
    fixed_run_seconds       integer CHECK (fixed_run_seconds IS NULL OR fixed_run_seconds >= 0),
    setup_interruptible     boolean NOT NULL DEFAULT false,
    run_interruptible       boolean NOT NULL DEFAULT true,
    queue_seconds           integer NOT NULL DEFAULT 0 CHECK (queue_seconds >= 0),
    move_seconds            integer NOT NULL DEFAULT 0 CHECK (move_seconds >= 0),
    wait_seconds            integer NOT NULL DEFAULT 0 CHECK (wait_seconds >= 0),
    pinned                  boolean NOT NULL DEFAULT false
);

CREATE TABLE sched_work_order_operation_resource_req (
    id                      uuid PRIMARY KEY,
    work_order_operation_id uuid NOT NULL REFERENCES work_order_operation(id),
    line_number             integer NOT NULL,
    resource_id             uuid REFERENCES sched_resource(id),
    group_id                uuid REFERENCES sched_resource_group(id),
    quantity                integer NOT NULL DEFAULT 1 CHECK (quantity >= 1),
    phase                   text NOT NULL DEFAULT 'setup_and_run' CHECK (phase IN ('setup_only', 'run_only', 'setup_and_run')),
    continuity              text NOT NULL DEFAULT 'same_instance' CHECK (continuity IN ('same_instance', 'any_qualified_per_segment')),
    is_primary              boolean NOT NULL DEFAULT false,
    UNIQUE (work_order_operation_id, line_number),
    CHECK ((resource_id IS NULL) <> (group_id IS NULL)),
    CHECK (NOT is_primary OR quantity = 1)
);
CREATE UNIQUE INDEX sched_wo_op_primary_uq
    ON sched_work_order_operation_resource_req (work_order_operation_id) WHERE is_primary;

CREATE TABLE sched_work_order_operation_req_capability (
    req_id        uuid NOT NULL REFERENCES sched_work_order_operation_resource_req(id),
    capability_id uuid NOT NULL REFERENCES sched_capability(id),
    PRIMARY KEY (req_id, capability_id)
);

CREATE TABLE sched_run (
    id                    uuid PRIMARY KEY,
    mrp_run_id            uuid REFERENCES mrp_run(id),
    admission_seq         bigint NOT NULL DEFAULT 0,
    simulation            boolean NOT NULL DEFAULT false,
    status                text NOT NULL CHECK (
                              status IN ('running', 'failed')
                              OR (simulation AND status = 'completed')
                              OR (NOT simulation AND status IN ('published', 'applied', 'stale', 'superseded'))
                          ),
    engine_version        text NOT NULL,
    planning_timezone     text NOT NULL,
    capacity_mode         text NOT NULL CHECK (capacity_mode IN ('infinite', 'finite')),
    direction             text NOT NULL CHECK (direction IN ('forward', 'backward')),
    material_mode         text NOT NULL CHECK (material_mode IN ('off', 'on')),
    dispatch_policy       text NOT NULL,
    lookahead_seconds     integer CHECK (lookahead_seconds IS NULL OR lookahead_seconds >= 0),
    respect_freeze_window boolean NOT NULL DEFAULT true,
    as_of_at              timestamptz NOT NULL,
    horizon_end_at        timestamptz NOT NULL,
    snapshot_uri          text,
    started_at            timestamptz NOT NULL DEFAULT now(),
    completed_at          timestamptz,
    error_message         text,
    CHECK (horizon_end_at > as_of_at),
    CHECK (capacity_mode <> 'infinite' OR simulation)
);

ALTER TABLE sched_planning_control
    ADD CONSTRAINT sched_control_auth_run_fk    FOREIGN KEY (authoritative_run_id) REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    ADD CONSTRAINT sched_control_applied_run_fk FOREIGN KEY (applied_run_id)       REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE;

CREATE TABLE sched_run_work_order_input (
    sched_run_id            uuid NOT NULL REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    work_order_id           uuid NOT NULL REFERENCES work_order(id),
    captured_updated_at     timestamptz, -- nullable on 0001 stand-in
    captured_status_id      integer NOT NULL,
    captured_quantity       numeric(18, 6) NOT NULL,
    captured_built_quantity numeric(18, 6) NOT NULL,
    captured_ops_hash       text NOT NULL,
    captured_exec_count     integer NOT NULL,
    PRIMARY KEY (sched_run_id, work_order_id)
);

CREATE TABLE sched_operation_schedule (
    id                 uuid PRIMARY KEY,
    sched_run_id       uuid NOT NULL REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    order_type         text NOT NULL CHECK (order_type IN ('work_order', 'commitment', 'planned_order', 'what_if')),
    order_id           uuid NOT NULL,
    operation_id       uuid NOT NULL,
    scheduled_start_at timestamptz,
    scheduled_end_at   timestamptz,
    setup_seconds      integer NOT NULL DEFAULT 0 CHECK (setup_seconds >= 0),
    run_seconds        integer NOT NULL DEFAULT 0 CHECK (run_seconds >= 0),
    tardiness_seconds  bigint NOT NULL DEFAULT 0 CHECK (tardiness_seconds >= 0),
    status             text NOT NULL CHECK (status IN ('scheduled', 'pinned', 'unscheduled')),
    blocking_reason    text,
    UNIQUE (sched_run_id, id),
    UNIQUE (sched_run_id, order_type, order_id, operation_id)
);

CREATE TABLE sched_resource_booking (
    id                    uuid PRIMARY KEY,
    sched_run_id          uuid NOT NULL REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    operation_schedule_id uuid NOT NULL,
    req_line_number       integer NOT NULL,
    resource_id           uuid REFERENCES sched_resource(id),
    group_id              uuid REFERENCES sched_resource_group(id),
    phase                 text NOT NULL CHECK (phase IN ('setup', 'run')),
    quantity              integer NOT NULL DEFAULT 1 CHECK (quantity >= 1),
    segment_start_at      timestamptz NOT NULL,
    segment_end_at        timestamptz NOT NULL,
    CHECK ((resource_id IS NULL) <> (group_id IS NULL)),
    CHECK (segment_end_at > segment_start_at),
    FOREIGN KEY (sched_run_id, operation_schedule_id) REFERENCES sched_operation_schedule(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE
);
CREATE INDEX sched_resource_booking_run_idx ON sched_resource_booking (sched_run_id);

CREATE TABLE sched_capacity_load (
    id               uuid PRIMARY KEY,
    sched_run_id     uuid NOT NULL REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    resource_id      uuid REFERENCES sched_resource(id),
    group_id         uuid REFERENCES sched_resource_group(id),
    bucket_start_at  timestamptz NOT NULL,
    bucket_end_at    timestamptz NOT NULL,
    capacity_seconds bigint NOT NULL CHECK (capacity_seconds >= 0),
    load_seconds     bigint NOT NULL CHECK (load_seconds >= 0),
    CHECK ((resource_id IS NULL) <> (group_id IS NULL)),
    CHECK (bucket_end_at > bucket_start_at)
);
CREATE INDEX sched_capacity_load_run_idx ON sched_capacity_load (sched_run_id);

CREATE TABLE sched_capacity_load_capability (
    capacity_load_id uuid NOT NULL REFERENCES sched_capacity_load(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    capability_id    uuid NOT NULL REFERENCES sched_capability(id),
    PRIMARY KEY (capacity_load_id, capability_id)
);

CREATE TABLE sched_exception (
    id             uuid PRIMARY KEY,
    sched_run_id   uuid NOT NULL REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    order_type     text,
    order_id       uuid,
    operation_id   uuid,
    resource_id    uuid REFERENCES sched_resource(id),
    group_id       uuid REFERENCES sched_resource_group(id),
    exception_type text NOT NULL CHECK (exception_type IN (
                       'overdue_start', 'insufficient_lead_time', 'material_delayed',
                       'material_unavailable', 'predecessor_delayed', 'predecessor_unscheduled',
                       'capacity_constrained', 'pinned_overlap', 'pinned_precedence_violation',
                       'pinned_material_violation', 'pinned_capability_violation', 'pinned_late',
                       'no_qualified_resource', 'unschedulable_window', 'capacity_overload',
                       'late_finish'
                   )),
    reason         text NOT NULL,
    timestamp_at   timestamptz,
    CHECK (resource_id IS NULL OR group_id IS NULL)
);
CREATE INDEX sched_exception_run_idx ON sched_exception (sched_run_id);

CREATE TABLE sched_dispatch_record (
    sched_run_id                       uuid NOT NULL REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    work_order_operation_id            uuid NOT NULL REFERENCES work_order_operation(id),
    production_assignment_id           uuid NOT NULL REFERENCES production_assignment(id),
    production_assignment_operation_id uuid NOT NULL REFERENCES production_assignment_operation(id),
    PRIMARY KEY (sched_run_id, work_order_operation_id)
);

INSERT INTO sched_planning_control DEFAULT VALUES;

-- Completion can record the snapshot timezone and outcome. After publication
-- only the status can change. Stale has no incoming transition.
CREATE FUNCTION guard_sched_run_update() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
DECLARE
    permitted record;
BEGIN
    permitted := OLD;
    IF OLD.status = 'running' AND NEW.simulation = OLD.simulation THEN
        IF NEW.status = 'running' THEN
            RETURN NEW;
        END IF;
        IF NEW.status IN ('failed', 'completed', 'published') THEN
            permitted.status := NEW.status;
            permitted.planning_timezone := NEW.planning_timezone;
            permitted.completed_at := NEW.completed_at;
            permitted.error_message := NEW.error_message;
        END IF;
    ELSIF (OLD.status = 'published' AND NEW.status IN ('applied', 'superseded'))
       OR (OLD.status = 'applied' AND NEW.status = 'superseded') THEN
        permitted.status := NEW.status;
    END IF;

    IF NEW IS NOT DISTINCT FROM permitted THEN
        RETURN NEW;
    END IF;
    RAISE EXCEPTION 'Invalid update to scheduling run % (% to %)', OLD.id, OLD.status, NEW.status
        USING ERRCODE = 'SC002', CONSTRAINT = 'sched_run_transition';
END;
$$;

CREATE TRIGGER sched_run_update_guard
    BEFORE UPDATE ON sched_run
    FOR EACH ROW WHEN (OLD.* IS DISTINCT FROM NEW.*)
    EXECUTE FUNCTION guard_sched_run_update();

-- Inserts check the whole statement. Row changes check both sides of a move.
CREATE FUNCTION guard_sched_output() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    load_ids uuid[];
    run_ids uuid[];
    run_id uuid;
    run_status text;
BEGIN
    IF TG_TABLE_NAME = 'sched_capacity_load_capability' THEN
        IF TG_OP = 'INSERT' THEN
            load_ids := ARRAY(SELECT DISTINCT capacity_load_id FROM inserted ORDER BY capacity_load_id);
        ELSE
            load_ids := ARRAY[OLD.capacity_load_id];
            IF TG_OP = 'UPDATE' AND OLD.capacity_load_id <> NEW.capacity_load_id THEN
                load_ids := array_append(load_ids, NEW.capacity_load_id);
            END IF;
        END IF;

        -- Hold the loads so another writer cannot change their runs.
        run_ids := ARRAY(
            SELECT sched_run_id FROM sched_capacity_load
            WHERE id = ANY(load_ids) ORDER BY id FOR SHARE
        );
        IF cardinality(run_ids) <> cardinality(load_ids) THEN
            RAISE EXCEPTION 'Cannot % % for a missing capacity load', TG_OP, TG_TABLE_NAME
                USING ERRCODE = 'SC001', CONSTRAINT = 'sched_output_run_running';
        END IF;
    ELSIF TG_OP = 'INSERT' THEN
        run_ids := ARRAY(SELECT DISTINCT sched_run_id FROM inserted ORDER BY sched_run_id);
    ELSE
        run_ids := ARRAY[OLD.sched_run_id, NEW.sched_run_id];
    END IF;

    -- Lock each distinct run once in ID order. FOR SHARE blocks publication.
    FOR run_id IN
        SELECT DISTINCT id FROM unnest(run_ids) AS runs(id) WHERE id IS NOT NULL ORDER BY id
    LOOP
        SELECT status INTO run_status FROM sched_run WHERE id = run_id FOR SHARE;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'Cannot % % for a missing run %', TG_OP, TG_TABLE_NAME, run_id
                USING ERRCODE = 'SC001', CONSTRAINT = 'sched_output_run_running';
        END IF;
        IF run_status <> 'running' THEN
            RAISE EXCEPTION 'Cannot % % for a % run %', TG_OP, TG_TABLE_NAME, run_status, run_id
                USING ERRCODE = 'SC001', CONSTRAINT = 'sched_output_run_running';
        END IF;
    END LOOP;
    IF TG_OP = 'INSERT' THEN
        RETURN NULL;
    END IF;
    IF TG_OP = 'DELETE' THEN
        RETURN OLD;
    END IF;
    RETURN NEW;
END;
$$;

-- Resolve scheduling tables in the installation schema before pg_temp.
DO $$
BEGIN
    EXECUTE format(
        'ALTER FUNCTION %1$I.guard_sched_output() SET search_path = pg_catalog, %1$I, pg_temp',
        current_schema()
    );
END;
$$;

CREATE TRIGGER sched_run_work_order_input_write_guard
    BEFORE UPDATE OR DELETE ON sched_run_work_order_input
    FOR EACH ROW EXECUTE FUNCTION guard_sched_output();
CREATE TRIGGER sched_run_work_order_input_insert_guard
    AFTER INSERT ON sched_run_work_order_input REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_sched_output();

CREATE TRIGGER sched_operation_schedule_write_guard
    BEFORE UPDATE OR DELETE ON sched_operation_schedule
    FOR EACH ROW EXECUTE FUNCTION guard_sched_output();
CREATE TRIGGER sched_operation_schedule_insert_guard
    AFTER INSERT ON sched_operation_schedule REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_sched_output();

CREATE TRIGGER sched_resource_booking_write_guard
    BEFORE UPDATE OR DELETE ON sched_resource_booking
    FOR EACH ROW EXECUTE FUNCTION guard_sched_output();
CREATE TRIGGER sched_resource_booking_insert_guard
    AFTER INSERT ON sched_resource_booking REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_sched_output();

CREATE TRIGGER sched_capacity_load_write_guard
    BEFORE UPDATE OR DELETE ON sched_capacity_load
    FOR EACH ROW EXECUTE FUNCTION guard_sched_output();
CREATE TRIGGER sched_capacity_load_insert_guard
    AFTER INSERT ON sched_capacity_load REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_sched_output();

CREATE TRIGGER sched_capacity_load_capability_write_guard
    BEFORE UPDATE OR DELETE ON sched_capacity_load_capability
    FOR EACH ROW EXECUTE FUNCTION guard_sched_output();
CREATE TRIGGER sched_capacity_load_capability_insert_guard
    AFTER INSERT ON sched_capacity_load_capability REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_sched_output();

CREATE TRIGGER sched_exception_write_guard
    BEFORE UPDATE OR DELETE ON sched_exception
    FOR EACH ROW EXECUTE FUNCTION guard_sched_output();
CREATE TRIGGER sched_exception_insert_guard
    AFTER INSERT ON sched_exception REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_sched_output();

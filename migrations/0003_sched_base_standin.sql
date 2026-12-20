-- Stand-in subset of the WAMN v0.101 base catalog for scheduling.
-- Omit status, type (except event type), non-site location, memo and audit
-- columns. Keep only employee numbers, scheduling fields and participants.
-- Omit execution lines, assignment links on actual operations and event payloads.

CREATE TABLE employee (
    id     uuid PRIMARY KEY DEFAULT uuidv7(),
    number text NOT NULL UNIQUE
);

-- The stand-in checks the equipment site and work center independently.
CREATE TABLE equipment (
    id               uuid PRIMARY KEY DEFAULT uuidv7(),
    number           text NOT NULL UNIQUE,
    name             text NOT NULL,
    site_location_id uuid NOT NULL,
    work_center_id   uuid REFERENCES work_center(id),
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id)
);

CREATE TABLE production_assignment (
    id               uuid PRIMARY KEY DEFAULT uuidv7(),
    number           text NOT NULL UNIQUE,
    site_location_id uuid NOT NULL,
    planned_start_at timestamptz,
    planned_end_at   timestamptz,
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id)
);

CREATE TABLE production_assignment_operation (
    id                       uuid PRIMARY KEY DEFAULT uuidv7(),
    production_assignment_id uuid NOT NULL REFERENCES production_assignment(id),
    line_number              integer NOT NULL,
    number                   text NOT NULL UNIQUE,
    work_order_operation_id  uuid NOT NULL REFERENCES work_order_operation(id),
    quantity                 numeric(18, 6) NOT NULL CHECK (quantity >= 0 AND quantity < 'Infinity'),
    uom_id                   uuid NOT NULL REFERENCES unit_of_measure(id),
    work_center_id           uuid REFERENCES work_center(id),
    planned_start_at         timestamptz,
    planned_end_at           timestamptz,
    UNIQUE (production_assignment_id, line_number)
);

CREATE TABLE production_assignment_operation_employee (
    production_assignment_operation_id uuid NOT NULL REFERENCES production_assignment_operation(id),
    employee_id                        uuid NOT NULL REFERENCES employee(id),
    PRIMARY KEY (production_assignment_operation_id, employee_id)
);

CREATE TABLE production_assignment_operation_equipment (
    production_assignment_operation_id uuid NOT NULL REFERENCES production_assignment_operation(id),
    equipment_id                       uuid NOT NULL REFERENCES equipment(id),
    PRIMARY KEY (production_assignment_operation_id, equipment_id)
);

CREATE TABLE production_execution (
    id               uuid PRIMARY KEY DEFAULT uuidv7(),
    number           text NOT NULL UNIQUE,
    site_location_id uuid NOT NULL,
    started_at       timestamptz,
    ended_at         timestamptz,
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id)
);

CREATE TABLE production_execution_operation (
    id                      uuid PRIMARY KEY DEFAULT uuidv7(),
    production_execution_id uuid NOT NULL REFERENCES production_execution(id),
    line_number             integer NOT NULL,
    number                  text NOT NULL UNIQUE,
    work_order_operation_id uuid NOT NULL REFERENCES work_order_operation(id),
    work_center_id          uuid NOT NULL REFERENCES work_center(id),
    completed_quantity      numeric(18, 6) CHECK (completed_quantity >= 0 AND completed_quantity < 'Infinity'),
    uom_id                  uuid REFERENCES unit_of_measure(id),
    started_at              timestamptz,
    ended_at                timestamptz,
    UNIQUE (production_execution_id, line_number),
    UNIQUE (production_execution_id, id)
);

CREATE TABLE production_execution_operation_employee (
    production_execution_operation_id uuid NOT NULL REFERENCES production_execution_operation(id),
    employee_id                       uuid NOT NULL REFERENCES employee(id),
    PRIMARY KEY (production_execution_operation_id, employee_id)
);

CREATE TABLE production_execution_operation_equipment (
    production_execution_operation_id uuid NOT NULL REFERENCES production_execution_operation(id),
    equipment_id                      uuid NOT NULL REFERENCES equipment(id),
    PRIMARY KEY (production_execution_operation_id, equipment_id)
);

CREATE TABLE production_execution_event_type (LIKE subsidiary_status INCLUDING ALL);
INSERT INTO production_execution_event_type (code, name) VALUES ('setup_completed', 'Setup completed');

CREATE TABLE production_execution_event (
    id                                uuid PRIMARY KEY DEFAULT uuidv7(),
    production_execution_id           uuid NOT NULL REFERENCES production_execution(id),
    production_execution_operation_id uuid,
    type_id                           integer NOT NULL REFERENCES production_execution_event_type(id),
    occurred_at                       timestamptz NOT NULL,
    FOREIGN KEY (production_execution_id, production_execution_operation_id)
        REFERENCES production_execution_operation(production_execution_id, id)
);

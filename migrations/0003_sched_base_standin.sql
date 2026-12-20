-- Stand-in subset of the WAMN v0.101 base catalog for scheduling.
-- Keep employee and equipment identities, executions and execution operations.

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

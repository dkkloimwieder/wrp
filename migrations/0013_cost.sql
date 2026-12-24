-- All amounts use one currency.
ALTER TABLE item
    ADD COLUMN unit_cost numeric CHECK (unit_cost >= 0 AND unit_cost < 1000000000000);

-- Cost of one hour of station time.
ALTER TABLE work_center
    ADD COLUMN labor_rate numeric CHECK (labor_rate >= 0 AND labor_rate < 1000000000000),
    ADD COLUMN overhead_rate numeric CHECK (overhead_rate >= 0 AND overhead_rate < 1000000000000);

ALTER TABLE item_source
    ADD COLUMN standard_lot_qty numeric(18, 6)
        CHECK (standard_lot_qty > 0 AND standard_lot_qty < 'Infinity'),
    ADD CONSTRAINT item_source_standard_lot_type_check
        CHECK (standard_lot_qty IS NULL OR source_type = 'make');

-- Only the standard cost calculation writes these rows. All values are for one base unit.
CREATE TABLE item_standard_cost (
    item_id          uuid NOT NULL,
    site_location_id uuid NOT NULL,
    item_source_id   uuid NOT NULL,
    cost_date        date NOT NULL,
    material_cost    numeric(24, 6) NOT NULL CHECK (material_cost >= 0),
    labor_cost       numeric(24, 6) NOT NULL CHECK (labor_cost >= 0),
    overhead_cost    numeric(24, 6) NOT NULL CHECK (overhead_cost >= 0),
    total_cost       numeric(25, 6) NOT NULL
        GENERATED ALWAYS AS (material_cost + labor_cost + overhead_cost) STORED,
    calculated_at    timestamptz NOT NULL,
    PRIMARY KEY (item_id, site_location_id),
    -- Calculated data must not block the deletion of an unused source.
    FOREIGN KEY (item_source_id, item_id, site_location_id)
        REFERENCES item_source(id, item_id, site_location_id) ON DELETE CASCADE
);
CREATE INDEX item_standard_cost_source_idx ON item_standard_cost (item_source_id);

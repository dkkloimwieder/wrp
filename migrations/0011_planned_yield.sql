-- quantity is good units. start_qty is units started, equal for purchases and transfers.
ALTER TABLE item_source
    ADD COLUMN yield_pct numeric NOT NULL DEFAULT 100,
    -- A long fraction could overflow the lot size, or could not be read at all.
    ADD CONSTRAINT item_source_yield_pct_check
        CHECK (yield_pct > 0 AND yield_pct <= 100 AND scale(yield_pct) <= 6),
    ADD CONSTRAINT item_source_yield_type_check CHECK (source_type = 'make' OR yield_pct = 100);

ALTER TABLE mrp_planned_order      ADD COLUMN start_qty numeric(18, 6);
ALTER TABLE mrp_firm_planned_order ADD COLUMN start_qty numeric(18, 6);
ALTER TABLE work_order             ADD COLUMN start_qty numeric(18, 6);

-- The guard refuses every change to a finished run. Disable it for this update only.
ALTER TABLE mrp_planned_order DISABLE TRIGGER mrp_planned_order_write_guard;
UPDATE mrp_planned_order SET start_qty = quantity;
ALTER TABLE mrp_planned_order ENABLE TRIGGER mrp_planned_order_write_guard;
UPDATE mrp_firm_planned_order SET start_qty = quantity;
UPDATE work_order SET start_qty = quantity;

ALTER TABLE mrp_planned_order
    ALTER COLUMN start_qty SET NOT NULL,
    ADD CONSTRAINT mrp_planned_order_start_qty_check
        CHECK (start_qty >= quantity AND (order_type = 'work' OR start_qty = quantity));
ALTER TABLE mrp_firm_planned_order
    ALTER COLUMN start_qty SET NOT NULL,
    ADD CONSTRAINT mrp_firm_planned_order_start_qty_check
        CHECK (start_qty >= quantity AND (order_type = 'work' OR start_qty = quantity));
ALTER TABLE work_order
    ALTER COLUMN start_qty SET NOT NULL,
    ADD CONSTRAINT work_order_start_qty_check
        CHECK (start_qty >= quantity AND start_qty < 'Infinity');

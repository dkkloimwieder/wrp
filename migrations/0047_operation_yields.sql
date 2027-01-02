LOCK TABLE item_source, bom_operation_line, work_order_operation_line, mrp_firm_planned_order, sim_run IN ACCESS EXCLUSIVE MODE;

DO $$
BEGIN
    IF EXISTS (SELECT FROM bom_operation_line WHERE scrap_allowance_rate <> 0)
       OR EXISTS (SELECT FROM work_order_operation_line WHERE scrap_allowance_rate <> 0) THEN
        RAISE EXCEPTION 'Cannot replace a nonzero scrap allowance';
    END IF;
    IF EXISTS (SELECT FROM item_source WHERE yield_pct <> 100) THEN
        RAISE EXCEPTION 'Cannot replace a source yield below 100';
    END IF;
    IF EXISTS (SELECT FROM mrp_firm_planned_order WHERE status = 'firmed') THEN
        RAISE EXCEPTION 'Cannot change yields because existing firmed orders lack saved operations and quantities per unit';
    END IF;
    IF EXISTS (SELECT FROM sim_run) THEN
        RAISE EXCEPTION 'Cannot change yields while simulation runs exist';
    END IF;
END
$$;

ALTER TABLE item_source DROP COLUMN yield_pct;
ALTER TABLE bom_operation ADD COLUMN operation_yield_pct numeric NOT NULL DEFAULT 100
    CHECK (operation_yield_pct > 0 AND operation_yield_pct <= 100 AND scale(operation_yield_pct) <= 6);
ALTER TABLE work_order_operation ADD COLUMN operation_yield_pct numeric NOT NULL DEFAULT 100
    CHECK (operation_yield_pct > 0 AND operation_yield_pct <= 100 AND scale(operation_yield_pct) <= 6);
ALTER TABLE bom_operation_line DROP COLUMN scrap_allowance_rate,
    ADD COLUMN component_yield_pct numeric NOT NULL DEFAULT 100
    CHECK (component_yield_pct > 0 AND component_yield_pct <= 100 AND scale(component_yield_pct) <= 6),
    ADD COLUMN variable_consumption boolean NOT NULL DEFAULT false;
ALTER TABLE work_order_operation_line DROP COLUMN scrap_allowance_rate,
    ADD COLUMN component_yield_pct numeric NOT NULL DEFAULT 100
    CHECK (component_yield_pct > 0 AND component_yield_pct <= 100 AND scale(component_yield_pct) <= 6),
    ADD COLUMN variable_consumption boolean NOT NULL DEFAULT false;

ALTER TABLE work_order_operation_line
    ADD COLUMN ratio_numerator numeric,
    ADD COLUMN ratio_denominator numeric,
    ADD CHECK ((ratio_numerator IS NULL AND ratio_denominator IS NULL) OR
        (ratio_numerator IS NOT NULL AND ratio_numerator >= 0 AND ratio_denominator IS NOT NULL AND ratio_denominator > 0));

-- Operation and line IDs describe the snapshot. A later catalog edit may remove them.
CREATE TABLE mrp_run_operation (
    mrp_run_id uuid NOT NULL REFERENCES mrp_run(id) ON DELETE RESTRICT ON UPDATE RESTRICT,
    bom_revision_id uuid NOT NULL REFERENCES bom_revision(id),
    bom_operation_id uuid NOT NULL,
    position integer NOT NULL CHECK (position > 0),
    operation_yield_pct numeric NOT NULL CHECK (operation_yield_pct > 0 AND operation_yield_pct <= 100 AND scale(operation_yield_pct) <= 6),
    input_pct numeric NOT NULL CHECK (input_pct > 0 AND input_pct <= 100 AND scale(input_pct) <= 6),
    PRIMARY KEY (mrp_run_id, bom_revision_id, position),
    UNIQUE (mrp_run_id, bom_operation_id)
);

CREATE TABLE mrp_run_component (
    mrp_run_id uuid NOT NULL REFERENCES mrp_run(id) ON DELETE RESTRICT ON UPDATE RESTRICT,
    bom_revision_id uuid NOT NULL REFERENCES bom_revision(id),
    bom_operation_line_id uuid NOT NULL,
    consuming_operation_id uuid NOT NULL,
    quantity_per_unit numeric NOT NULL CHECK (quantity_per_unit > 0 AND quantity_per_unit < 'Infinity'),
    conversion_rate numeric NOT NULL CHECK (conversion_rate > 0 AND conversion_rate < 'Infinity'),
    component_stock_rate numeric CHECK (component_stock_rate > 0 AND component_stock_rate < 'Infinity'),
    component_yield_pct numeric NOT NULL CHECK (component_yield_pct > 0 AND component_yield_pct <= 100 AND scale(component_yield_pct) <= 6),
    variable_consumption boolean NOT NULL,
    PRIMARY KEY (mrp_run_id, bom_operation_line_id)
);

CREATE TABLE mrp_firm_operation (
    firm_planned_order_id uuid NOT NULL REFERENCES mrp_firm_planned_order(id) ON DELETE CASCADE,
    bom_operation_id uuid NOT NULL,
    position integer NOT NULL CHECK (position > 0),
    operation_yield_pct numeric NOT NULL CHECK (operation_yield_pct > 0 AND operation_yield_pct <= 100 AND scale(operation_yield_pct) <= 6),
    input_pct numeric NOT NULL CHECK (input_pct > 0 AND input_pct <= 100 AND scale(input_pct) <= 6),
    PRIMARY KEY (firm_planned_order_id, position),
    UNIQUE (firm_planned_order_id, bom_operation_id)
);

ALTER TABLE mrp_planned_order ADD COLUMN parent_stock_rate numeric CHECK (parent_stock_rate > 0 AND parent_stock_rate < 'Infinity');

ALTER TABLE mrp_firm_planned_order
    ADD COLUMN origin_snapshot_at timestamptz,
    ADD COLUMN origin_split_index integer,
    ADD COLUMN origin_admission_seq bigint;
COMMENT ON COLUMN mrp_firm_planned_order.first_need_date IS 'Earliest pegged need at firming.';
COMMENT ON COLUMN mrp_firm_planned_order.refill_date IS 'Day of a late safety stock refill at firming.';

ALTER TABLE mrp_firm_planned_order_line
    ADD COLUMN consuming_operation_id uuid,
    ADD COLUMN from_phantom boolean NOT NULL DEFAULT false,
    ADD COLUMN component_yield_pct numeric NOT NULL DEFAULT 100
        CHECK (component_yield_pct > 0 AND component_yield_pct <= 100 AND scale(component_yield_pct) <= 6),
    ADD COLUMN variable_consumption boolean NOT NULL DEFAULT false,
    ADD COLUMN ratio_numerator numeric,
    ADD COLUMN ratio_denominator numeric,
    ADD CHECK ((ratio_numerator IS NULL AND ratio_denominator IS NULL) OR
        (ratio_numerator IS NOT NULL AND ratio_numerator >= 0 AND ratio_denominator IS NOT NULL AND ratio_denominator > 0));

CREATE TRIGGER mrp_run_operation_write_guard
    BEFORE UPDATE OR DELETE ON mrp_run_operation
    FOR EACH ROW EXECUTE FUNCTION guard_mrp_output();
CREATE TRIGGER mrp_run_operation_insert_guard
    AFTER INSERT ON mrp_run_operation REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_mrp_output_insert();

CREATE TRIGGER mrp_run_component_write_guard
    BEFORE UPDATE OR DELETE ON mrp_run_component
    FOR EACH ROW EXECUTE FUNCTION guard_mrp_output();
CREATE TRIGGER mrp_run_component_insert_guard
    AFTER INSERT ON mrp_run_component REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_mrp_output_insert();

DROP FUNCTION open_part_need(numeric,numeric,numeric,numeric,numeric,boolean,numeric,numeric);

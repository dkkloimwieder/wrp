LOCK TABLE item_source, bom_operation_line, work_order_operation_line, sim_run IN ACCESS EXCLUSIVE MODE;

DO $$
BEGIN
    IF EXISTS (SELECT FROM bom_operation_line WHERE scrap_allowance_rate <> 0)
       OR EXISTS (SELECT FROM work_order_operation_line WHERE scrap_allowance_rate <> 0) THEN
        RAISE EXCEPTION 'Cannot replace a nonzero scrap allowance';
    END IF;
    IF EXISTS (SELECT FROM item_source WHERE yield_pct <> 100) THEN
        RAISE EXCEPTION 'Cannot replace a source yield below 100';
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

ALTER TABLE mrp_planned_order ADD COLUMN route_yields jsonb NOT NULL DEFAULT '{}';
ALTER TABLE mrp_firm_planned_order ADD COLUMN route_yields jsonb NOT NULL DEFAULT '{}';

ALTER TABLE work_order_operation_line
    ADD COLUMN ratio_numerator numeric,
    ADD COLUMN ratio_denominator numeric,
    ADD CHECK ((ratio_numerator IS NULL AND ratio_denominator IS NULL) OR
        (ratio_numerator IS NOT NULL AND ratio_numerator >= 0 AND ratio_denominator IS NOT NULL AND ratio_denominator > 0));
ALTER TABLE mrp_firm_planned_order_line ADD COLUMN consuming_operation_id uuid;

-- Exact division keeps a small positive remainder even on a large order.
CREATE FUNCTION part_balance(amount numeric, divisor numeric, whole_units boolean) RETURNS numeric
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN CASE WHEN whole_units THEN div(amount, divisor) + sign(mod(amount, divisor))
        ELSE div(amount * 1000000 + divisor * 0.5, divisor) * 0.000001 END;

DROP FUNCTION open_part_need(numeric,numeric,numeric,numeric,numeric,boolean,numeric,numeric);

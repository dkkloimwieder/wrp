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

CREATE FUNCTION route_loss(started numeric, yields numeric[], actual numeric[], completed numeric[] DEFAULT NULL) RETURNS numeric
    LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE AS $$
DECLARE
    basis numeric := started;
    pct numeric := 100;
    units numeric := started;
    good numeric;
    i integer;
BEGIN
    FOR i IN 1..coalesce(cardinality(yields),0) LOOP
        pct := round(pct * yields[i] / 100, 6);
        good := greatest(0, least(units,coalesce(completed[i],0)) - actual[i]);
        IF units - actual[i] < basis * pct / 100 OR good > basis * pct / 100 THEN
            basis := greatest(good, least(units - actual[i], basis * pct / 100));
            pct := 100;
        END IF;
        units := basis * pct / 100;
    END LOOP;
    RETURN started - units;
END
$$;

-- Exact division keeps a small positive remainder even on a large order.
CREATE FUNCTION part_balance(amount numeric, divisor numeric, whole_units boolean) RETURNS numeric
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN CASE WHEN whole_units THEN div(amount, divisor) + sign(mod(amount, divisor))
        ELSE div(amount * 1000000 + divisor * 0.5, divisor) * 0.000001 END;

DROP FUNCTION open_part_need(numeric,numeric,numeric,numeric,numeric,boolean,numeric,numeric);
CREATE FUNCTION open_part_need(expected numeric, per_unit numeric, component_yield_pct numeric,
        consumed numeric, rate numeric, whole_units boolean,
        start_qty numeric, scrapped_before numeric,
        numerator numeric DEFAULT NULL, denominator numeric DEFAULT NULL) RETURNS numeric
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN CASE
        WHEN numerator IS NOT NULL AND rate IS NOT NULL AND
             part_balance(numerator * start_qty, denominator, whole_units) = expected
            THEN part_balance(greatest(0, (numerator * (start_qty - scrapped_before) * 100
                          - consumed * denominator * component_yield_pct) * rate),
                          denominator * component_yield_pct, whole_units)
        WHEN scrapped_before = 0 AND component_yield_pct = 100
            THEN open_need((expected - consumed) * rate, whole_units)
        WHEN expected IS NULL OR rate IS NULL THEN NULL
        WHEN scrapped_before > 0 AND scrapped_before >= start_qty THEN 0
        WHEN open_need(per_unit * start_qty * rate, whole_units) = expected * rate
            THEN part_balance(greatest(0, (per_unit * (start_qty - scrapped_before) * 100
                              - consumed * component_yield_pct) * rate), component_yield_pct, whole_units)
        WHEN scrapped_before = 0
            THEN open_need((expected * 100 - consumed * component_yield_pct) * rate
                           / component_yield_pct, whole_units)
        ELSE part_balance(greatest(0, (expected * (start_qty - scrapped_before) * 100
                          - consumed * start_qty * component_yield_pct) * rate),
                          start_qty * component_yield_pct, whole_units)
    END;

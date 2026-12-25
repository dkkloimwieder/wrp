-- Units that a work order lost, in the unit of the work order. The total is the sum of its
-- operations. The units started never change, so start_qty - scrapped_quantity are left.
ALTER TABLE work_order
    ADD COLUMN scrapped_quantity numeric(18, 6) NOT NULL DEFAULT 0
        CONSTRAINT work_order_scrapped_quantity_check
        CHECK (scrapped_quantity >= 0 AND scrapped_quantity <= start_qty),
    ADD CONSTRAINT work_order_units_left_check
        CHECK (quantity <= start_qty - scrapped_quantity);

-- The operation tells which parts the lost units used. This column has the unit of the work
-- order and not the unit of the operation.
ALTER TABLE work_order_operation
    ADD COLUMN scrapped_quantity numeric(18, 6) NOT NULL DEFAULT 0
        CHECK (scrapped_quantity >= 0 AND scrapped_quantity < 'Infinity');

-- NULL if the run is older than these values.
ALTER TABLE sim_result
    ADD COLUMN scrapped_value numeric(24, 6) CHECK (scrapped_value >= 0),
    ADD COLUMN reduced_orders integer CHECK (reduced_orders >= 0);

-- Units that an order lost at the operations before the given line number. These units never
-- reached the operation. Call it only for orders with scrap, because most orders have none.
CREATE FUNCTION scrapped_before(order_id uuid, operation_line integer) RETURNS numeric
    LANGUAGE sql STABLE PARALLEL SAFE
    RETURN (SELECT coalesce(sum(o.scrapped_quantity), 0) FROM work_order_operation o
            WHERE o.work_order_id = order_id AND o.line_number < operation_line);

-- Open need of one input line of a job in base units. MRP, the postings and the scheduler
-- must agree on it. expected is the need of all started units before the allowance.
-- per_unit is the need of one started unit with the allowance, or NULL if nobody knows it.
-- expected can be rounded already, so prefer the ratio while both numbers still agree.
-- Divide last and round once. The need of an unknown quantity or unit is unknown.
CREATE FUNCTION open_part_need(expected numeric, per_unit numeric, allowance numeric,
        consumed numeric, rate numeric, whole_units boolean,
        start_qty numeric, scrapped_before numeric) RETURNS numeric
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN CASE
        WHEN scrapped_before = 0
            THEN open_need((expected * (1 + allowance) - consumed) * rate, whole_units)
        WHEN expected IS NULL OR rate IS NULL THEN NULL
        WHEN scrapped_before >= start_qty THEN 0
        WHEN open_need(per_unit * start_qty * rate, whole_units) = expected * (1 + allowance) * rate
            THEN open_need(greatest(0, per_unit * (start_qty - scrapped_before) - consumed) * rate,
                           whole_units)
        WHEN whole_units
            THEN div(greatest(0, expected * (1 + allowance) * (start_qty - scrapped_before)
                                 - consumed * start_qty) * rate, start_qty)
                 + sign(mod(greatest(0, expected * (1 + allowance) * (start_qty - scrapped_before)
                                        - consumed * start_qty) * rate, start_qty))
        ELSE round(greatest(0, expected * (1 + allowance) * (start_qty - scrapped_before)
                               - consumed * start_qty) * rate / start_qty, 6)
    END;

ALTER TABLE sales_order_line ADD COLUMN firmed_at timestamptz,
    ADD CONSTRAINT firm_sale_needs_promise CHECK (firmed_at IS NULL OR promised_at IS NOT NULL);
ALTER TABLE sales_order_line_release ADD COLUMN firmed_at timestamptz;

DROP FUNCTION sales_line_date(text, timestamptz, timestamptz);

-- The planner passes timestamps. A data set preview passes the original local dates.
CREATE FUNCTION sales_line_date(preference text, promised anyelement, requested anyelement, firmed timestamptz)
RETURNS anyelement LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT CASE WHEN firmed IS NOT NULL THEN promised
                WHEN preference = 'requested' THEN coalesce(requested, promised)
                ELSE coalesce(promised, requested) END
$$;

CREATE FUNCTION protect_firm_sale() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    order_number text;
BEGIN
    SELECT number INTO order_number FROM sales_order WHERE id = OLD.sales_order_id;
    RAISE EXCEPTION 'Unfirm sales order %, line % before changing the item, pool, unit, quantity or promise.',
        order_number, OLD.line_number USING ERRCODE = '23514', CONSTRAINT = 'firm_sale_unchanged';
END
$$;

CREATE TRIGGER protect_firm_sale BEFORE UPDATE ON sales_order_line
    FOR EACH ROW WHEN (OLD.firmed_at IS NOT NULL AND
        (OLD.item_id, OLD.demand_pool_id, OLD.uom_id, OLD.ordered_quantity, OLD.promised_at)
        IS DISTINCT FROM
        (NEW.item_id, NEW.demand_pool_id, NEW.uom_id, NEW.ordered_quantity, NEW.promised_at))
    EXECUTE FUNCTION protect_firm_sale();

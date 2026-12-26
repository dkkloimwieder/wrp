-- Dates that MRP reads from the run that planned a firm order. A clear deletes the run and
-- first copies them here for the firm orders that stay. Otherwise MRP orders the same units again.
ALTER TABLE mrp_firm_planned_order
    ADD COLUMN first_need_date date,
    ADD COLUMN refill_date date;
COMMENT ON COLUMN mrp_firm_planned_order.first_need_date IS
    'Earliest need with a peg to the planned order. Filled only when its run is deleted.';
COMMENT ON COLUMN mrp_firm_planned_order.refill_date IS
    'Day of a late refill of the safety stock. Filled only when its run is deleted.';

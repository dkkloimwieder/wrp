ALTER TABLE mrp_planned_order ADD COLUMN mrp_start_date date, ADD COLUMN mrp_due_date date;
ALTER TABLE mrp_firm_planned_order ADD COLUMN mrp_start_date date, ADD COLUMN mrp_due_date date;

UPDATE mrp_firm_planned_order
SET mrp_start_date = release_date, mrp_due_date = coalesce(first_need_date, available_date);

ALTER TABLE system_setting
    ADD COLUMN firm_window_days integer DEFAULT 7 CHECK (firm_window_days >= 0),
    ADD COLUMN open_order_tolerance_days integer NOT NULL DEFAULT 5 CHECK (open_order_tolerance_days >= 0),
    ADD COLUMN capacity_period_days integer NOT NULL DEFAULT 1 CHECK (capacity_period_days IN (1, 7)),
    ADD COLUMN combine_start text NOT NULL DEFAULT 'fixed' CHECK (combine_start IN ('first_need', 'fixed'));

ALTER TABLE mrp_run
    ADD COLUMN open_order_tolerance_days integer CHECK (open_order_tolerance_days >= 0),
    ADD COLUMN capacity_period_days integer CHECK (capacity_period_days IN (1, 7)),
    ADD COLUMN combine_start text CHECK (combine_start IN ('first_need', 'fixed'));

ALTER TABLE sched_run
    ADD COLUMN firm_window_days integer CHECK (firm_window_days >= 0),
    ADD COLUMN firmed_orders integer CHECK (firmed_orders >= 0);

-- Work orders can have different progress at each operation. Keep the
-- quantity used to size this slot, in the operation's unit.
ALTER TABLE sched_operation_schedule
    ADD COLUMN remaining_qty numeric CHECK (remaining_qty >= 0 AND remaining_qty < 'Infinity');

-- The values that the proposals for too little stock and for supply risk need. They are null for a
-- run from before this migration.
ALTER TABLE sim_item_check
    -- Average units of one day in the common pool, not rounded.
    ADD COLUMN daily_demand numeric CHECK (daily_demand >= 0),
    -- Late days of a line that belong to the item, rounded up, at 90 percent of these lines in
    -- all trials. 0 without such a line.
    ADD COLUMN late_days_p90 integer CHECK (late_days_p90 >= 0),
    -- Days late of a late delivery, rounded up, at 90 percent of the late deliveries of all
    -- trials. 0 without a late delivery.
    ADD COLUMN delivery_days_late_p90 integer CHECK (delivery_days_late_p90 >= 0);

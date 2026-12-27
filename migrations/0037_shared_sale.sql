-- Older runs only record the last source.
ALTER TABLE sched_sale
    ADD COLUMN made boolean,
    ADD COLUMN transferred boolean,
    DROP CONSTRAINT sched_sale_end,
    ADD CONSTRAINT sched_sale_end CHECK (
        CASE status
            WHEN 'scheduled' THEN num_nonnulls(usable_at, late_s, late_days) = 3 AND reason IS NULL
                AND last_order_id IS NULL
                AND (num_nonnulls(last_operation_id, last_transfer_id) = 1
                    OR (last_operation_id IS NULL AND last_transfer_id IS NULL
                        AND (made IS TRUE OR transferred IS TRUE)))
            ELSE num_nonnulls(usable_at, late_s, late_days) = 0 AND reason IS NOT NULL
                AND num_nonnulls(last_operation_id, last_transfer_id, last_order_id)
                    = CASE reason WHEN 'not_in_schedule' THEN 0 ELSE 1 END
        END
    );

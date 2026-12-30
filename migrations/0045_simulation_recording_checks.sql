-- Counts, durations and quantities need a value for every recorded trial.
ALTER TABLE sim_center_detail
    ADD CHECK ((0 <= ALL(gap_s) AND
                0 <= ALL(waiting_s) AND
                0 <= ALL(stop_open_s) AND
                0 <= ALL(stop_open_once_s)) IS TRUE);
ALTER TABLE sim_purchase_day
    ADD CHECK ((0 <= ALL(orders) AND
                0 <= ALL(deliveries) AND
                0 <= ALL(on_time) AND
                0 <= ALL(late_days)) IS TRUE),
    ADD CHECK (0 <= ALL(highest_late_days));
ALTER TABLE sim_item_order_day
    ADD CHECK ((0 <= ALL(orders) AND
                0 <= ALL(order_qty) AND
                0 <= ALL(setup_s) AND
                0 <= ALL(reduced_orders)) IS TRUE);
ALTER TABLE sim_plan_change
    ADD CHECK ((0 <= ALL(changed_qty) AND
                0 <= ALL(planned_qty)) IS TRUE);

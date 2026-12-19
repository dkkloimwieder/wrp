-- MRP sections 3.2 and 3.3 deviations: the singleton owns the planning
-- timezone, and a successful simulation has its own terminal status.
ALTER TABLE mrp_planning_control
    ADD COLUMN planning_timezone text NOT NULL DEFAULT 'UTC';

ALTER TABLE mrp_run DROP CONSTRAINT mrp_run_status_check;
-- Before this migration successful simulations finished as stale.
UPDATE mrp_run SET status = 'completed' WHERE simulation AND status = 'stale';
ALTER TABLE mrp_run ADD CONSTRAINT mrp_run_status_check CHECK (
    status IN ('running', 'failed')
    OR (simulation AND status = 'completed')
    OR (NOT simulation AND status IN ('published', 'stale', 'superseded'))
);

-- Base catalog deviation: the stand-in uses exclusive open and closed
-- flags for releases. Cancelled releases have both flags false. Give each
-- check its own name because 0001 copied the purchase check to sales.
ALTER TABLE purchase_order_line_release_status
    DROP CONSTRAINT purchase_order_line_release_status_check,
    ADD CONSTRAINT purchase_order_line_release_status_open_closed_check CHECK (NOT (open AND closed));
ALTER TABLE sales_order_line_release_status
    DROP CONSTRAINT purchase_order_line_release_status_check,
    ADD CONSTRAINT sales_order_line_release_status_open_closed_check CHECK (NOT (open AND closed));

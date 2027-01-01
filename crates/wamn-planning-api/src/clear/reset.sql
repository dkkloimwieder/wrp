-- The rest of a total reset. No other table has a row that names a pool or a subsidiary.
DELETE FROM demand_pool;
DELETE FROM subsidiary;
-- Migration 0001 makes the same pool.
INSERT INTO demand_pool (number, name, type_id, status_id, is_default)
VALUES ('COMMON', 'Common',
        (SELECT id FROM demand_pool_type WHERE code = 'common'),
        (SELECT id FROM demand_pool_status WHERE code = 'active'), true);
-- Only the time zone stays.
UPDATE system_setting SET plan_capacity = DEFAULT, capacity_limit_pct = DEFAULT,
    sales_date = DEFAULT, supply_links = DEFAULT, firm_window_days = DEFAULT, open_order_tolerance_days = DEFAULT,
    capacity_period_days = DEFAULT, combine_start = DEFAULT,
    capacity_buffer_days = DEFAULT, max_plan_rows = DEFAULT, combine_days = DEFAULT,
    holding_cost_pct = DEFAULT;

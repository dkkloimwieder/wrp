-- Run after pipeline.sql in the same transaction.
UPDATE item_source SET min_order_qty = 2, max_order_qty = 9 WHERE source_type = 'make';

INSERT INTO vendor (number, name, type_id, status_id)
SELECT 'V2', 'Second supplier', type_id, status_id FROM vendor WHERE number = 'V';
INSERT INTO vendor_calendar (vendor_id, calendar_id)
SELECT (SELECT id FROM vendor WHERE number = 'V2'), calendar_id
FROM vendor_calendar WHERE vendor_id = (SELECT id FROM vendor WHERE number = 'V');

-- Families 0 and 3 keep the five-day source at priority 1.
INSERT INTO item_source (id, item_id, site_location_id, source_type, vendor_id, priority, lead_time_days)
SELECT uuidv7(), material, depot, 'buy', (SELECT id FROM vendor WHERE number = 'V2'), 2, 2
FROM family WHERE n % 4 IN (0, 3);

-- Both source dates are inclusive in the planning timezone.
UPDATE item_source s SET expiration_at = (f.day0 + 39)::timestamp AT TIME ZONE cfg.timezone
FROM family f CROSS JOIN system_setting cfg
WHERE f.n % 4 = 1 AND s.item_id = f.material AND s.site_location_id = f.depot;
INSERT INTO item_source (id, item_id, site_location_id, source_type, vendor_id, effective_at,
                         lead_time_days, min_order_qty, order_multiple)
SELECT uuidv7(), material, depot, 'buy', (SELECT id FROM vendor WHERE number = 'V2'),
       (day0 + 40)::timestamp AT TIME ZONE cfg.timezone, 5, 6, 2
FROM family CROSS JOIN system_setting cfg WHERE n % 4 = 1;

UPDATE item_source s SET min_order_qty = 10, max_order_qty = 20
FROM family f WHERE f.n % 4 = 2 AND s.item_id = f.material AND s.site_location_id = f.depot;
UPDATE item_planning_policy p SET lot_sizing_rule = 'poq', period_order_days = 7
FROM family f WHERE f.n % 4 = 2 AND p.item_id = f.material AND p.site_location_id = f.depot;

UPDATE item_planning_policy p SET planning_time_fence_days = 3
FROM family f WHERE f.n % 4 = 3 AND p.item_id = f.material AND p.site_location_id = f.depot;

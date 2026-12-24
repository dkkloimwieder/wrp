-- Each family has a finished item, a subassembly and a purchased material.
-- The depot buys material and sends it to the plant for both assemblies.
SET LOCAL TIME ZONE 'UTC';
INSERT INTO subsidiary (number, name, status_id)
VALUES ('S', 'Company', (SELECT id FROM subsidiary_status WHERE code = 'active'));

INSERT INTO calendar (id, code, name, workday_mask) VALUES
    (uuidv7(), 'plant', 'Weekdays', 31),
    (uuidv7(), 'depot', 'Daily', 127);
INSERT INTO location (id, subsidiary_id, number, type_id, site, site_location_id, status_id)
SELECT site, (SELECT id FROM subsidiary), code, (SELECT id FROM location_type WHERE code = 'site'),
       true, site, (SELECT id FROM location_status WHERE code = 'active')
FROM (SELECT uuidv7() AS site, code FROM calendar) sites;
INSERT INTO location_calendar (site_location_id, calendar_id)
SELECT l.id, c.id FROM location l JOIN calendar c ON c.code = l.number;

INSERT INTO vendor (number, name, type_id, status_id)
VALUES ('V', 'Supplier', (SELECT id FROM vendor_type WHERE code = 'standard'),
        (SELECT id FROM vendor_status WHERE code = 'active'));
INSERT INTO vendor_calendar (vendor_id, calendar_id)
SELECT v.id, c.id FROM vendor v CROSS JOIN calendar c WHERE c.code = 'plant';
INSERT INTO customer (number, name, type_id, status_id)
VALUES ('C', 'Customer', (SELECT id FROM customer_type WHERE code = 'standard'),
        (SELECT id FROM customer_status WHERE code = 'active'));
INSERT INTO work_center (site_location_id, number, name, type_id, status_id)
SELECT id, 'WC', 'Assembly', (SELECT id FROM work_center_type WHERE code = 'standard'),
       (SELECT id FROM work_center_status WHERE code = 'active')
FROM location WHERE number = 'plant';

INSERT INTO shift_calendar (id, code, name) VALUES (uuidv7(), 'DAY', 'Day shift');
INSERT INTO shift_calendar_window (id, shift_calendar_id, weekday, start_time, end_time)
SELECT uuidv7(), id, generate_series(0, 4), '08:00', '16:00' FROM shift_calendar;
INSERT INTO work_center_shift_calendar (work_center_id, shift_calendar_id)
SELECT w.id, c.id FROM work_center w CROSS JOIN shift_calendar c;

INSERT INTO unit_of_measure_type (code, name) VALUES ('count', 'Count');
INSERT INTO unit_of_measure (uom_type_id, code, name, base, conversion_rate)
SELECT id, 'EA', 'Each', true, 1 FROM unit_of_measure_type;

CREATE TEMP TABLE family ON COMMIT DROP AS
SELECT n, day0, uuidv7() AS product, uuidv7() AS part, uuidv7() AS material,
       (SELECT id FROM location WHERE number = 'plant') AS plant,
       (SELECT id FROM location WHERE number = 'depot') AS depot,
       (SELECT id FROM unit_of_measure) AS unit,
       uuidv7() AS po, uuidv7() AS so
FROM workload;
INSERT INTO item (id, number, name, uom_type_id, stock_uom_id, type_id, status_id)
SELECT i.id, i.prefix || n, i.prefix || n, (SELECT id FROM unit_of_measure_type), unit,
       (SELECT id FROM item_type WHERE code = 'inventory'),
       (SELECT id FROM item_status WHERE code = 'active')
FROM family CROSS JOIN LATERAL (VALUES (product, 'FG'), (part, 'P'), (material, 'M')) i(id, prefix);

INSERT INTO item_planning_policy (item_id, site_location_id, planning_method, safety_stock_qty)
SELECT i.id, i.site, 'mrp', i.buffer
FROM family CROSS JOIN LATERAL (VALUES (product, plant, 0), (part, plant, 0),
                                      (material, plant, 0), (material, depot, 5)) i(id, site, buffer);
INSERT INTO item_source (id, item_id, site_location_id, source_type, vendor_id, lead_time_days)
SELECT uuidv7(), material, depot, 'buy', (SELECT id FROM vendor), 5 FROM family;
INSERT INTO item_source (id, item_id, site_location_id, source_type, src_site_location_id, lead_time_days)
SELECT uuidv7(), material, plant, 'transfer', depot, 2 FROM family;

CREATE TEMP TABLE assembly ON COMMIT DROP AS
SELECT f.*, a.output_item, a.code, uuidv7() AS recipe, uuidv7() AS revision, uuidv7() AS operation
FROM family f CROSS JOIN LATERAL (VALUES (product, 'FG' || n), (part, 'P' || n)) a(output_item, code);
INSERT INTO bom (id, number, type_id, status_id)
SELECT recipe, code, (SELECT id FROM bom_type WHERE code = 'standard'),
       (SELECT id FROM bom_status WHERE code = 'active') FROM assembly;
INSERT INTO bom_item (bom_id, item_id) SELECT recipe, output_item FROM assembly;
INSERT INTO bom_site (bom_id, site_location_id) SELECT recipe, plant FROM assembly;
INSERT INTO bom_revision (id, bom_id, site_location_id, revision, number, status_id)
SELECT revision, recipe, plant, 'A', code || '-A',
       (SELECT id FROM bom_revision_status WHERE code = 'active') FROM assembly;
-- Seven hours of setup plus one hour per unit gives the source's two
-- working days for lots of 2 to 9 units. One unit fits in one shift.
INSERT INTO bom_operation (id, bom_revision_id, line_number, number, type_id, status_id,
                           work_center_id, setup_time, run_rate)
SELECT operation, revision, 1, code, (SELECT id FROM bom_operation_type WHERE code = 'standard'),
       (SELECT id FROM bom_operation_status WHERE code = 'active'), (SELECT id FROM work_center),
       25200, 1
FROM assembly;
INSERT INTO bom_operation_line (bom_operation_id, line_number, number, type_id, status_id,
                                requirement_id, item_id, quantity_per_unit, uom_id)
SELECT operation, i.line, code || '-' || i.line,
       (SELECT id FROM bom_operation_line_type WHERE code = 'input'),
       (SELECT id FROM bom_operation_line_status WHERE code = 'active'),
       (SELECT id FROM operation_requirement WHERE code = 'material'), i.component, i.qty, unit
FROM assembly CROSS JOIN LATERAL (VALUES (1, material, 2), (2, part, 1)) i(line, component, qty)
WHERE i.component <> output_item;
INSERT INTO item_source (id, item_id, site_location_id, source_type, bom_id, bom_revision_id, lead_time_days)
SELECT uuidv7(), output_item, plant, 'make', recipe, revision, 2 FROM assembly;

-- Open supply covers part of the early demand.
INSERT INTO purchase_order (id, number, subsidiary_id, type_id, status_id, vendor_id, site_location_id)
SELECT po, 'PO' || n, (SELECT id FROM subsidiary), (SELECT id FROM purchase_order_type WHERE code = 'standard'),
       (SELECT id FROM purchase_order_status WHERE code = 'open'), (SELECT id FROM vendor), depot
FROM family;
INSERT INTO purchase_order_line (purchase_order_id, line_number, number, status_id, item_id,
                                 ordered_quantity, uom_id, promised_at)
SELECT po, 1, 'PO' || n, (SELECT id FROM purchase_order_line_status WHERE code = 'open'),
       material, 20, unit, day0 + 3 FROM family;
INSERT INTO work_order (number, subsidiary_id, type_id, status_id, site_location_id, item_id, bom_id,
                        bom_revision_id, quantity, start_qty, uom_id, planned_start_at, planned_end_at)
SELECT 'WO' || n, (SELECT id FROM subsidiary), (SELECT id FROM work_order_type WHERE code = 'standard'),
       (SELECT id FROM work_order_status WHERE code = 'open'), plant, part, recipe,
       revision, 4, 4, unit, day0 + 2, day0 + 4 FROM assembly WHERE output_item = part;
INSERT INTO work_order_operation (work_order_id, line_number, number, type_id, status_id, work_center_id,
                                  planned_start_at, planned_end_at, bom_operation_id)
SELECT w.id, 1, w.number, (SELECT id FROM work_order_operation_type WHERE code = 'standard'),
       (SELECT id FROM work_order_operation_status WHERE code = 'open'), o.work_center_id,
       w.planned_start_at, w.planned_end_at, o.id
FROM work_order w JOIN bom_operation o ON o.bom_revision_id = w.bom_revision_id;
INSERT INTO work_order_operation_line (work_order_operation_id, line_number, number, type_id, status_id,
                                       requirement_id, item_id, expected_quantity, uom_id, bom_operation_line_id)
SELECT o.id, 1, o.number, (SELECT id FROM work_order_operation_line_type WHERE code = 'input'),
       (SELECT id FROM work_order_operation_line_status WHERE code = 'open'),
       l.requirement_id, l.item_id, w.quantity * l.quantity_per_unit, l.uom_id, l.id
FROM work_order_operation o JOIN work_order w ON w.id = o.work_order_id
JOIN bom_operation_line l ON l.bom_operation_id = o.bom_operation_id;

-- Ten sales lines and five forecast buckets per family over 140 days.
INSERT INTO sales_order (id, number, subsidiary_id, type_id, status_id, customer_id, site_location_id)
SELECT so, 'SO' || n, (SELECT id FROM subsidiary), (SELECT id FROM sales_order_type WHERE code = 'standard'),
       (SELECT id FROM sales_order_status WHERE code = 'open'), (SELECT id FROM customer), plant
FROM family;
INSERT INTO sales_order_line (sales_order_id, line_number, number, status_id, item_id,
                              ordered_quantity, uom_id, requested_at)
SELECT so, k, 'SO' || n || '-' || k, (SELECT id FROM sales_order_line_status WHERE code = 'open'),
       product, 3 + (n + k) % 7, unit, day0 + n % 7 + 14 * (k - 1)
FROM family CROSS JOIN generate_series(1, 10) k;
INSERT INTO demand_forecast (id, item_id, site_location_id, demand_pool_id, bucket_date, quantity, uom_id)
SELECT uuidv7(), product, plant, default_demand_pool_id(), day0 + n % 7 + 28 * k, 8, unit
FROM family CROSS JOIN generate_series(0, 4) k;

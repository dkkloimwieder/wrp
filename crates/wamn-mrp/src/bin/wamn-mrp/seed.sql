-- Both sites work every day so the same offsets work on any starting weekday.
DO $demo$
DECLARE
    day_zero date := current_setting('wamn.demo_date')::date;
    issued timestamptz := day_zero::timestamp AT TIME ZONE 'UTC';
    delivery timestamptz := (day_zero + 5)::timestamp AT TIME ZONE 'UTC';
    owner_id uuid := uuidv7();
    plant uuid := uuidv7();
    depot uuid := uuidv7();
    supplier uuid := uuidv7();
    buyer uuid := uuidv7();
    family uuid := uuidv7();
    each_unit uuid := uuidv7();
    pump uuid := uuidv7();
    rotor uuid := uuidv7();
    bearing uuid := uuidv7();
    shaft uuid := uuidv7();
    pump_bom uuid := uuidv7();
    rotor_bom uuid := uuidv7();
    pump_rev uuid := uuidv7();
    rotor_rev uuid := uuidv7();
    assembly uuid := uuidv7();
    machining uuid := uuidv7();
    po uuid := uuidv7();
BEGIN
    INSERT INTO subsidiary (id, number, name, status_id)
    VALUES (owner_id, 'DEMO', 'Demo Manufacturing', (SELECT id FROM subsidiary_status WHERE code = 'active'));

    INSERT INTO location (id, subsidiary_id, number, name, type_id, site, site_location_id, status_id)
    SELECT site_id, owner_id, code, label, (SELECT id FROM location_type WHERE code = 'site'),
           true, site_id, (SELECT id FROM location_status WHERE code = 'active')
    FROM (VALUES (plant, 'PLANT', 'Plant'), (depot, 'DC', 'Distribution Center')) sites(site_id, code, label);

    INSERT INTO location (subsidiary_id, number, type_id, parent_location_id, site_location_id, status_id)
    SELECT owner_id, number || '-BIN', (SELECT id FROM location_type WHERE code = 'bin'),
           id, id, (SELECT id FROM location_status WHERE code = 'active')
    FROM location WHERE id IN (plant, depot);

    WITH calendars AS (
        INSERT INTO calendar (id, code, name, workday_mask)
        SELECT uuidv7(), 'DEMO-' || number, name, 127 FROM location WHERE id IN (plant, depot)
        RETURNING id, code
    )
    INSERT INTO location_calendar (site_location_id, calendar_id)
    SELECT l.id, c.id FROM location l JOIN calendars c ON 'DEMO-' || l.number = c.code
    WHERE l.id IN (plant, depot);

    INSERT INTO vendor (id, number, name, type_id, status_id)
    VALUES (supplier, 'DEMO-V', 'Parts Supply', (SELECT id FROM vendor_type WHERE code = 'standard'),
            (SELECT id FROM vendor_status WHERE code = 'active'));
    INSERT INTO vendor_calendar (vendor_id, calendar_id)
    SELECT supplier, calendar_id FROM location_calendar WHERE site_location_id = plant;
    INSERT INTO customer (id, number, name, type_id, status_id)
    VALUES (buyer, 'DEMO-C', 'Pump Service', (SELECT id FROM customer_type WHERE code = 'standard'),
            (SELECT id FROM customer_status WHERE code = 'active'));

    INSERT INTO unit_of_measure_type (id, code, name, whole_units)
    VALUES (family, 'DEMO-COUNT', 'Count', true);
    INSERT INTO unit_of_measure (id, uom_type_id, code, name, base, conversion_rate)
    VALUES (each_unit, family, 'DEMO-EA', 'Each', true, 1);
    INSERT INTO item (id, number, name, uom_type_id, stock_uom_id, type_id, status_id)
    SELECT item_key, code, label, family, each_unit, (SELECT id FROM item_type WHERE code = 'inventory'),
           (SELECT id FROM item_status WHERE code = 'active')
    FROM (VALUES (pump, 'PUMP', 'Pump'), (rotor, 'ROTOR', 'Rotor assembly'),
                 (bearing, 'BEARING', 'Bearing'), (shaft, 'SHAFT', 'Rotor shaft')) parts(item_key, code, label);

    INSERT INTO work_center (site_location_id, number, name, type_id, status_id)
    SELECT plant, code, label, (SELECT id FROM work_center_type WHERE code = 'standard'),
           (SELECT id FROM work_center_status WHERE code = 'active')
    FROM (VALUES ('ASSY', 'Assembly'), ('MACH', 'Machining')) centers(code, label);

    INSERT INTO bom (id, number, type_id, status_id)
    SELECT bom_key, code, (SELECT id FROM bom_type WHERE code = 'standard'),
           (SELECT id FROM bom_status WHERE code = 'active')
    FROM (VALUES (pump_bom, 'BOM-PUMP'), (rotor_bom, 'BOM-ROTOR')) bills(bom_key, code);
    INSERT INTO bom_item (bom_id, item_id) VALUES (pump_bom, pump), (rotor_bom, rotor);
    INSERT INTO bom_site (bom_id, site_location_id) VALUES (pump_bom, plant), (rotor_bom, plant);
    INSERT INTO bom_revision (id, bom_id, site_location_id, revision, number, status_id)
    SELECT rev, b.id, plant, 'A', b.number || '-PLANT-A',
           (SELECT id FROM bom_revision_status WHERE code = 'active')
    FROM (VALUES (pump_rev, pump_bom), (rotor_rev, rotor_bom)) revs(rev, bill)
    JOIN bom b ON b.id = bill;
    INSERT INTO bom_operation (id, bom_revision_id, line_number, number, operation_yield_pct, work_center_id, type_id, status_id)
    SELECT op, r.id, 10, r.number || '-10', 100, w.id,
           (SELECT id FROM bom_operation_type WHERE code = 'standard'),
           (SELECT id FROM bom_operation_status WHERE code = 'active')
    FROM (VALUES (assembly, pump_rev, 'ASSY'), (machining, rotor_rev, 'MACH')) ops(op, rev, center)
    JOIN bom_revision r ON r.id = rev
    JOIN work_center w ON w.site_location_id = plant AND w.number = center;
    INSERT INTO bom_operation_line (bom_operation_id, line_number, number, item_id,
                                   quantity_per_unit, component_yield_pct, variable_consumption, uom_id, type_id, status_id, requirement_id)
    SELECT o.id, seq, o.number || '-' || seq, part, qty, 100, false, each_unit,
           (SELECT id FROM bom_operation_line_type WHERE code = 'input'),
           (SELECT id FROM bom_operation_line_status WHERE code = 'active'),
           (SELECT id FROM operation_requirement WHERE code = 'material')
    FROM (VALUES (assembly, 1, rotor, 1), (assembly, 2, bearing, 2),
                 (machining, 1, shaft, 1)) inputs(op, seq, part, qty)
    JOIN bom_operation o ON o.id = op;

    INSERT INTO item_planning_policy (item_id, site_location_id, planning_method)
    SELECT id, plant, 'mrp' FROM item WHERE id IN (pump, rotor, bearing, shaft)
    UNION ALL SELECT pump, depot, 'mrp';
    INSERT INTO item_source (id, item_id, site_location_id, source_type, lead_time_days, bom_id, bom_revision_id)
    VALUES (uuidv7(), pump, plant, 'make', 3, pump_bom, pump_rev),
           (uuidv7(), rotor, plant, 'make', 2, rotor_bom, rotor_rev);
    INSERT INTO item_source (id, item_id, site_location_id, source_type, lead_time_days, vendor_id)
    VALUES (uuidv7(), bearing, plant, 'buy', 10, supplier), (uuidv7(), shaft, plant, 'buy', 4, supplier);
    INSERT INTO item_source (id, item_id, site_location_id, source_type, lead_time_days, src_site_location_id)
    VALUES (uuidv7(), pump, depot, 'transfer', 2, plant);

    -- Independent service demand for spare bearings.
    INSERT INTO demand_forecast (id, item_id, site_location_id, demand_pool_id, bucket_date, quantity, uom_id)
    VALUES (uuidv7(), bearing, plant, default_demand_pool_id(), day_zero + 30, 3, each_unit);

    -- Stock covers the first sale. The second drives one lot at each level.
    INSERT INTO inventory (item_id, location_id, demand_pool_id, quantity, uom_id, type_id, status_id)
    SELECT part, l.id, default_demand_pool_id(), qty, each_unit,
           (SELECT id FROM inventory_type WHERE code = 'stock'),
           (SELECT id FROM inventory_status WHERE code = 'active')
    FROM (VALUES (pump, depot, 2), (bearing, plant, 4)) stock(part, site_id, qty)
    JOIN location l ON l.parent_location_id = site_id AND l.number IN ('PLANT-BIN', 'DC-BIN');

    INSERT INTO purchase_order (id, number, subsidiary_id, site_location_id, vendor_id, issued_at, type_id, status_id)
    VALUES (po, 'DEMO-PO', owner_id, plant, supplier, issued,
            (SELECT id FROM purchase_order_type WHERE code = 'standard'),
            (SELECT id FROM purchase_order_status WHERE code = 'open'));
    INSERT INTO purchase_order_line (purchase_order_id, line_number, number, item_id, uom_id,
                                     ordered_quantity, requested_at, promised_at, status_id)
    VALUES (po, 1, 'DEMO-PO-1', bearing, each_unit, 6, delivery, delivery,
            (SELECT id FROM purchase_order_line_status WHERE code = 'open'));

    WITH sales AS (
        INSERT INTO sales_order (number, subsidiary_id, site_location_id, customer_id, issued_at, type_id, status_id)
        SELECT code, owner_id, depot, buyer, issued, (SELECT id FROM sales_order_type WHERE code = 'standard'),
               (SELECT id FROM sales_order_status WHERE code = 'open')
        FROM (VALUES ('DEMO-SO1'), ('DEMO-SO2')) orders(code)
        RETURNING id, number
    )
    INSERT INTO sales_order_line (sales_order_id, line_number, number, item_id, uom_id,
                                  ordered_quantity, requested_at, promised_at, status_id)
    SELECT s.id, 1, s.number || '-1', pump, each_unit, qty,
           (day_zero + days)::timestamp AT TIME ZONE 'UTC', (day_zero + days)::timestamp AT TIME ZONE 'UTC',
           (SELECT id FROM sales_order_line_status WHERE code = 'open')
    FROM sales s JOIN (VALUES ('DEMO-SO1', 2, 3), ('DEMO-SO2', 10, 14)) demand(code, qty, days)
    ON s.number = demand.code;
END
$demo$;

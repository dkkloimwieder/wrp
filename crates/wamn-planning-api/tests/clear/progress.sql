-- Progress of the demo orders: releases, receipts, production, scrap, stock and reservations.
-- The converted orders are one work order for the pump, one for the rotor and one transfer.
INSERT INTO sales_order_line_release
    (sales_order_line_id, release_number, number, type_id, status_id, scheduled_at, quantity)
SELECT id, 1, number || '-R', (SELECT min(id) FROM sales_order_line_release_type),
       (SELECT id FROM sales_order_line_release_status WHERE code = 'open'), promised_at, 2
FROM sales_order_line WHERE number = 'DEMO-SO1-1';
INSERT INTO purchase_order_line_release
    (purchase_order_line_id, release_number, number, type_id, status_id, scheduled_at, quantity)
SELECT id, 1, number || '-R', (SELECT min(id) FROM purchase_order_line_release_type),
       (SELECT id FROM purchase_order_line_release_status WHERE code = 'open'), promised_at, 6
FROM purchase_order_line WHERE number = 'DEMO-PO-1';

INSERT INTO receipt (number, purchase_order_id, site_location_id, type_id, status_id)
SELECT 'RECEIPT-P', id, site_location_id, (SELECT min(id) FROM receipt_type),
       (SELECT id FROM receipt_status WHERE code = 'posted')
FROM purchase_order WHERE number = 'DEMO-PO';
INSERT INTO receipt (number, transfer_order_id, site_location_id, type_id, status_id)
SELECT 'RECEIPT-T', id, dst_site_location_id, (SELECT min(id) FROM receipt_type),
       (SELECT id FROM receipt_status WHERE code = 'posted')
FROM transfer_order;
INSERT INTO receipt_line
    (receipt_id, line_number, number, status_id, purchase_order_line_id,
     purchase_order_line_release_id, received_quantity, uom_id, location_id)
SELECT r.id, 1, 'RECEIPT-P-1', (SELECT id FROM receipt_line_status WHERE code = 'posted'), l.id,
       e.id, 1, l.uom_id, b.id
FROM receipt r JOIN purchase_order_line l USING (purchase_order_id)
JOIN purchase_order_line_release e ON e.purchase_order_line_id = l.id
JOIN location b ON b.number = 'PLANT-BIN' WHERE r.number = 'RECEIPT-P';
INSERT INTO receipt_line
    (receipt_id, line_number, number, status_id, transfer_order_line_id, received_quantity,
     uom_id, location_id)
SELECT r.id, 1, 'RECEIPT-T-1', (SELECT id FROM receipt_line_status WHERE code = 'posted'), l.id,
       1, l.uom_id, b.id
FROM receipt r JOIN transfer_order_line l USING (transfer_order_id)
JOIN location b ON b.number = 'DC-BIN' WHERE r.number = 'RECEIPT-T';
UPDATE purchase_order_line SET received_quantity = 1 WHERE number = 'DEMO-PO-1';
UPDATE transfer_order_line SET fulfilled_quantity = 1, received_quantity = 1;

INSERT INTO lot (id, item_id, status_id)
SELECT 'LOT-T', id, (SELECT id FROM lot_status WHERE code = 'active')
FROM item WHERE number = 'BEARING';
INSERT INTO inventory
    (id, item_id, lot_id, quantity, uom_id, location_id, type_id, status_id)
SELECT 'RECEIVED', l.item_id, 'LOT-T', 1, l.uom_id, b.id,
       (SELECT id FROM inventory_type WHERE code = 'stock'),
       (SELECT id FROM inventory_status WHERE code = 'active')
FROM purchase_order_line l JOIN location b ON b.number = 'PLANT-BIN' WHERE l.number = 'DEMO-PO-1';

UPDATE work_order_operation o SET scrapped_quantity = 1 FROM work_order w JOIN item i ON i.id = w.item_id
WHERE o.work_order_id = w.id AND i.number = 'ROTOR';
UPDATE work_order w SET scrapped_quantity = 1, quantity = quantity - 1, built_quantity = 2
FROM item i WHERE i.id = w.item_id AND i.number = 'ROTOR';
-- One record has both work orders and one only the pump.
INSERT INTO production_execution (number, site_location_id, started_at, ended_at)
SELECT n.number, id, '2026-01-05T08:00Z', '2026-01-05T09:00Z'
FROM location CROSS JOIN (VALUES ('BOTH'), ('PUMP')) n(number) WHERE location.number = 'PLANT';
INSERT INTO production_execution_operation
    (production_execution_id, line_number, number, work_order_operation_id, work_center_id,
     completed_quantity, uom_id, started_at, ended_at)
SELECT e.id, row_number() OVER (PARTITION BY e.id ORDER BY i.number),
       e.number || '-' || i.number, o.id, o.work_center_id, 0, w.uom_id, e.started_at, e.ended_at
FROM production_execution e, work_order_operation o JOIN work_order w ON w.id = o.work_order_id
JOIN item i ON i.id = w.item_id WHERE e.number = 'BOTH' OR i.number = 'PUMP';
-- A container and a part in process, and a part of the stock in this container.
INSERT INTO inventory (id, composite, location_id, type_id, status_id, work_order_operation_id)
SELECT 'CONTAINER', true, b.id, (SELECT id FROM inventory_type WHERE code = 'composite'),
       (SELECT id FROM inventory_status WHERE code = 'active'), o.id
FROM work_order_operation o JOIN work_order w ON w.id = o.work_order_id
JOIN item i ON i.id = w.item_id JOIN location b ON b.number = 'PLANT-BIN'
WHERE i.number = 'PUMP';
INSERT INTO inventory
    (id, item_id, quantity, uom_id, location_id, type_id, status_id, parent_inventory_id,
     work_order_operation_id)
SELECT n.id, i.id, 1, w.uom_id, c.location_id, (SELECT id FROM inventory_type WHERE code = n.type),
       (SELECT id FROM inventory_status WHERE code = 'active'), c.id,
       CASE WHEN n.type = 'wip' THEN c.work_order_operation_id END
FROM inventory c, item i, work_order w, (VALUES ('IN-PROCESS', 'wip'), ('PART', 'stock')) n(id, type)
WHERE c.id = 'CONTAINER' AND i.number = 'SHAFT' AND w.id = (SELECT work_order_id FROM work_order_operation WHERE id = c.work_order_operation_id);

-- Rules of the scheduler for one operation of a work order.
INSERT INTO sched_capability (id, code, name) VALUES (uuidv7(), 'SKILL', 'Skill');
INSERT INTO sched_work_order_operation_policy (work_order_operation_id, fixed_run_s)
SELECT id, 600 FROM work_order_operation;
INSERT INTO sched_resource_capability (id, resource_id, capability_id)
SELECT uuidv7(), r.id, c.id FROM sched_resource r, sched_capability c;
INSERT INTO sched_work_order_operation_resource_req
    (id, work_order_operation_id, line_number, resource_id, is_primary)
SELECT uuidv7(), o.id, 1, r.id, true
FROM work_order_operation o JOIN sched_resource r USING (work_center_id);
INSERT INTO sched_work_order_operation_req_capability (req_id, capability_id)
SELECT q.id, c.id FROM sched_work_order_operation_resource_req q, sched_capability c;

-- Two reservations. Each line has another supply.
INSERT INTO allocation (number, site_location_id, type_id, status_id)
SELECT n.number, id, (SELECT id FROM allocation_type WHERE code = 'order_commit'),
       (SELECT id FROM allocation_status WHERE code = 'active')
FROM location CROSS JOIN (VALUES ('PARTS'), ('PUMPS')) n(number) WHERE location.number = 'PLANT';
INSERT INTO allocation_line
    (allocation_id, line_number, number, status_id, item_id, demand_pool_id, quantity, uom_id,
     supply_inventory_id, origin_receipt_line_id, supply_purchase_order_line_id,
     supply_work_order_id, supply_transfer_order_line_id,
     demand_work_order_operation_line_id, demand_transfer_order_line_id,
     demand_sales_order_line_id)
SELECT a.id, n.line, a.number || '-' || n.line,
       (SELECT id FROM allocation_line_status WHERE code = 'active'), i.id, p.id, 1, i.stock_uom_id,
       CASE WHEN n.supply = 'stock' THEN 'RECEIVED' END,
       CASE WHEN n.supply = 'stock' THEN (SELECT id FROM receipt_line WHERE number = 'RECEIPT-P-1') END,
       CASE WHEN n.supply = 'purchase' THEN (SELECT id FROM purchase_order_line WHERE number = 'DEMO-PO-1') END,
       CASE WHEN n.supply = 'work' THEN (SELECT id FROM work_order WHERE item_id = i.id) END,
       CASE WHEN n.supply = 'transfer' THEN (SELECT id FROM transfer_order_line) END,
       CASE WHEN n.need = 'work' THEN (SELECT id FROM work_order_operation_line WHERE item_id = i.id) END,
       CASE WHEN n.need = 'transfer' THEN (SELECT id FROM transfer_order_line) END,
       CASE WHEN n.need = 'sales' THEN (SELECT id FROM sales_order_line WHERE number = 'DEMO-SO2-1') END
FROM (VALUES ('PARTS', 1, 'BEARING', 'stock', 'work'), ('PARTS', 2, 'BEARING', 'purchase', 'work'),
             ('PUMPS', 1, 'PUMP', 'work', 'transfer'), ('PUMPS', 2, 'PUMP', 'transfer', 'sales'))
     n(number, line, item, supply, need)
JOIN allocation a USING (number) JOIN item i ON i.number = n.item
JOIN demand_pool p ON p.number = 'COMMON';

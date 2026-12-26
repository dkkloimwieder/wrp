-- Everything that goes with the orders in clear_order. No statement here changes stored data.
-- The planner knows nothing about the size of a new table.
ANALYZE clear_order;

-- A converted firm order cannot exist without its order.
INSERT INTO clear_order
SELECT 'firm', f.id FROM clear_order o
JOIN mrp_firm_planned_order f ON f.converted_purchase_order_id = o.id WHERE o.type = 'purchase'
UNION ALL
SELECT 'firm', f.id FROM clear_order o
JOIN mrp_firm_planned_order f ON f.converted_work_order_id = o.id WHERE o.type = 'work'
UNION ALL
SELECT 'firm', f.id FROM clear_order o
JOIN mrp_firm_planned_order f ON f.converted_transfer_order_id = o.id WHERE o.type = 'transfer'
ON CONFLICT DO NOTHING;
ANALYZE clear_order;

-- The operations of the deleted work orders.
CREATE TEMP TABLE clear_operation (id uuid PRIMARY KEY) ON COMMIT DROP;
INSERT INTO clear_operation
SELECT p.id FROM clear_order o JOIN work_order_operation p ON p.work_order_id = o.id
WHERE o.type = 'work';
ANALYZE clear_operation;

-- All stock, or only the stock in process of the deleted operations.
CREATE TEMP TABLE clear_stock (id text PRIMARY KEY) ON COMMIT DROP;
INSERT INTO clear_stock
SELECT id FROM inventory WHERE EXISTS (SELECT FROM clear_order WHERE type = 'stock')
UNION
SELECT i.id FROM clear_operation p JOIN inventory i ON i.work_order_operation_id = p.id
UNION
SELECT i.id FROM clear_item c JOIN inventory i ON i.item_id = c.id;
ANALYZE clear_stock;

-- A line can name another order than its receipt.
CREATE TEMP TABLE clear_receipt_line (id uuid PRIMARY KEY) ON COMMIT DROP;
INSERT INTO clear_receipt_line
SELECT l.id FROM clear_order o JOIN receipt r ON r.purchase_order_id = o.id
JOIN receipt_line l ON l.receipt_id = r.id WHERE o.type = 'purchase'
UNION
SELECT l.id FROM clear_order o JOIN receipt r ON r.transfer_order_id = o.id
JOIN receipt_line l ON l.receipt_id = r.id WHERE o.type = 'transfer'
UNION
SELECT l.id FROM clear_order o JOIN purchase_order_line p ON p.purchase_order_id = o.id
JOIN receipt_line l ON l.purchase_order_line_id = p.id WHERE o.type = 'purchase'
UNION
SELECT l.id FROM clear_order o JOIN transfer_order_line t ON t.transfer_order_id = o.id
JOIN receipt_line l ON l.transfer_order_line_id = t.id WHERE o.type = 'transfer';
ANALYZE clear_receipt_line;

-- A reservation goes if its need, its supply or its receipt goes.
CREATE TEMP TABLE clear_reservation (id uuid PRIMARY KEY, allocation_id uuid) ON COMMIT DROP;
INSERT INTO clear_reservation
SELECT a.id, a.allocation_id FROM clear_order o
JOIN sales_order_line l ON l.sales_order_id = o.id
JOIN allocation_line a ON a.demand_sales_order_line_id = l.id WHERE o.type = 'sales'
UNION
SELECT a.id, a.allocation_id FROM clear_order o
JOIN purchase_order_line l ON l.purchase_order_id = o.id
JOIN allocation_line a ON a.supply_purchase_order_line_id = l.id WHERE o.type = 'purchase'
UNION
SELECT a.id, a.allocation_id FROM clear_order o
JOIN transfer_order_line l ON l.transfer_order_id = o.id
JOIN allocation_line a ON a.supply_transfer_order_line_id = l.id WHERE o.type = 'transfer'
UNION
SELECT a.id, a.allocation_id FROM clear_order o
JOIN transfer_order_line l ON l.transfer_order_id = o.id
JOIN allocation_line a ON a.demand_transfer_order_line_id = l.id WHERE o.type = 'transfer'
UNION
SELECT a.id, a.allocation_id FROM clear_order o
JOIN allocation_line a ON a.supply_work_order_id = o.id WHERE o.type = 'work'
UNION
SELECT a.id, a.allocation_id FROM clear_operation p
JOIN work_order_operation_line l ON l.work_order_operation_id = p.id
JOIN allocation_line a ON a.demand_work_order_operation_line_id = l.id
UNION
SELECT a.id, a.allocation_id FROM clear_stock s
JOIN allocation_line a ON a.supply_inventory_id = s.id
UNION
SELECT a.id, a.allocation_id FROM clear_receipt_line l
JOIN allocation_line a ON a.origin_receipt_line_id = l.id;
ANALYZE clear_reservation;

-- A production record goes with its last operation.
CREATE TEMP TABLE clear_execution (id uuid PRIMARY KEY) ON COMMIT DROP;
INSERT INTO clear_execution
SELECT DISTINCT e.production_execution_id FROM clear_operation p
JOIN production_execution_operation e ON e.work_order_operation_id = p.id
WHERE NOT EXISTS (
    SELECT FROM production_execution_operation other
    WHERE other.production_execution_id = e.production_execution_id
      AND NOT EXISTS (SELECT FROM clear_operation WHERE id = other.work_order_operation_id));
ANALYZE clear_execution;

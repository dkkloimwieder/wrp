-- Deletes the selection of select.sql, parents last. The result tables are already empty, so
-- the checks of the foreign keys are fast.
DELETE FROM allocation_line USING clear_reservation c WHERE allocation_line.id = c.id;
DELETE FROM allocation WHERE id IN (SELECT allocation_id FROM clear_reservation)
    AND NOT EXISTS (SELECT FROM allocation_line l WHERE l.allocation_id = allocation.id);
DELETE FROM receipt_line USING clear_receipt_line c WHERE receipt_line.id = c.id;
DELETE FROM receipt USING clear_order o
    WHERE o.type = 'purchase' AND receipt.purchase_order_id = o.id;
DELETE FROM receipt USING clear_order o
    WHERE o.type = 'transfer' AND receipt.transfer_order_id = o.id;
DELETE FROM production_execution_operation e USING clear_operation c
    WHERE e.work_order_operation_id = c.id;
DELETE FROM production_execution USING clear_execution c WHERE production_execution.id = c.id;

-- Its lines and its hours follow by CASCADE.
DELETE FROM mrp_firm_planned_order USING clear_order o
    WHERE o.type = 'firm' AND mrp_firm_planned_order.id = o.id;

DELETE FROM sales_order_line_release r USING sales_order_line l, clear_order o
    WHERE r.sales_order_line_id = l.id AND o.type = 'sales' AND l.sales_order_id = o.id;
DELETE FROM sales_order_line USING clear_order o
    WHERE o.type = 'sales' AND sales_order_line.sales_order_id = o.id;
DELETE FROM sales_order USING clear_order o WHERE o.type = 'sales' AND sales_order.id = o.id;
DELETE FROM demand_forecast USING clear_order o
    WHERE o.type = 'forecast' AND demand_forecast.id = o.id;

DELETE FROM purchase_order_line_release r USING purchase_order_line l, clear_order o
    WHERE r.purchase_order_line_id = l.id AND o.type = 'purchase' AND l.purchase_order_id = o.id;
DELETE FROM purchase_order_line USING clear_order o
    WHERE o.type = 'purchase' AND purchase_order_line.purchase_order_id = o.id;
DELETE FROM purchase_order USING clear_order o
    WHERE o.type = 'purchase' AND purchase_order.id = o.id;
DELETE FROM transfer_order_line USING clear_order o
    WHERE o.type = 'transfer' AND transfer_order_line.transfer_order_id = o.id;
DELETE FROM transfer_order USING clear_order o
    WHERE o.type = 'transfer' AND transfer_order.id = o.id;

-- Stock that stays loses only the link to its container.
UPDATE inventory SET parent_inventory_id = NULL
    WHERE parent_inventory_id IN (SELECT id FROM clear_stock)
      AND NOT EXISTS (SELECT FROM clear_stock c WHERE c.id = inventory.id);
DELETE FROM inventory USING clear_stock c WHERE inventory.id = c.id;
DELETE FROM lot WHERE EXISTS (SELECT FROM clear_order WHERE type = 'stock')
    OR item_id IN (SELECT id FROM clear_item);

DELETE FROM sched_work_order_operation_req_capability r
    USING sched_work_order_operation_resource_req q, clear_operation c
    WHERE r.req_id = q.id AND q.work_order_operation_id = c.id;
DELETE FROM sched_work_order_operation_resource_req q USING clear_operation c
    WHERE q.work_order_operation_id = c.id;
DELETE FROM sched_work_order_operation_policy p USING clear_operation c
    WHERE p.work_order_operation_id = c.id;
DELETE FROM work_order_operation_line l USING clear_operation c
    WHERE l.work_order_operation_id = c.id;
DELETE FROM work_order_operation USING clear_operation c WHERE work_order_operation.id = c.id;
DELETE FROM work_order USING clear_order o WHERE o.type = 'work' AND work_order.id = o.id;

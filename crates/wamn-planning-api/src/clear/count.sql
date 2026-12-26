SELECT 'sales_orders', count(*) FROM clear_order WHERE type = 'sales'
UNION ALL SELECT 'forecasts', count(*) FROM clear_order WHERE type = 'forecast'
UNION ALL SELECT 'purchase_orders', count(*) FROM clear_order WHERE type = 'purchase'
UNION ALL SELECT 'work_orders', count(*) FROM clear_order WHERE type = 'work'
UNION ALL SELECT 'transfer_orders', count(*) FROM clear_order WHERE type = 'transfer'
UNION ALL SELECT 'firm_orders', count(*) FROM clear_order WHERE type = 'firm'
UNION ALL SELECT 'receipts',
    (SELECT count(*) FROM receipt r JOIN clear_order o ON o.id = r.purchase_order_id
     WHERE o.type = 'purchase')
    + (SELECT count(*) FROM receipt r JOIN clear_order o ON o.id = r.transfer_order_id
       WHERE o.type = 'transfer')
UNION ALL SELECT 'production_records', count(*) FROM clear_execution
UNION ALL SELECT 'reservations', count(*) FROM clear_reservation
UNION ALL SELECT 'stock', count(*) FROM clear_stock JOIN inventory USING (id)
    WHERE work_order_operation_id IS NULL
UNION ALL SELECT 'stock_in_process', count(*) FROM clear_stock JOIN inventory USING (id)
    WHERE work_order_operation_id IS NOT NULL
UNION ALL SELECT 'lots', count(*) FROM lot
    WHERE EXISTS (SELECT FROM clear_order WHERE type = 'stock')
    OR item_id IN (SELECT id FROM clear_item)
UNION ALL SELECT 'items', count(*) FROM clear_item

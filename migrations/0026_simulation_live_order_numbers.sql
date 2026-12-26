-- A run now stores the numbers of each sales order, so that a deletion of the orders does not
-- take them away. Fill them for the stored runs. An order that is already gone stays null.
ALTER TABLE sim_line_result DISABLE TRIGGER sim_line_result_write_guard;
UPDATE sim_line_result r SET sales_order_number = o.number, sales_order_line_number = l.number
  FROM sales_order_line l JOIN sales_order o ON o.id = l.sales_order_id
 WHERE l.id = r.sales_order_line_id AND r.sales_order_number IS NULL;
ALTER TABLE sim_line_result ENABLE TRIGGER sim_line_result_write_guard;

COMMENT ON COLUMN sim_line_result.sales_order_number IS
    'Number at the start of the run. Null only in an old run whose order was already deleted. A reader takes the present number of an existing order first.';
COMMENT ON COLUMN sim_line_result.sales_order_line_number IS
    'Number of the line at the start of the run, with the rules of sales_order_number.';

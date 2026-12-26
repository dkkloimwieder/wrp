-- Numbers of a sales order and of its line that are in no live table. Null for an order of the
-- database, because its number can change and the reader joins the present one.
ALTER TABLE sim_line_result
    ADD COLUMN sales_order_number text,
    ADD COLUMN sales_order_line_number text,
    ADD CONSTRAINT sim_line_result_numbers
        CHECK ((sales_order_number IS NULL) = (sales_order_line_number IS NULL));

-- A foreign key check reads these columns for each deleted order, operation and receipt line.
-- Without an index, each check reads the complete table.
CREATE INDEX receipt_purchase_idx ON receipt (purchase_order_id)
    WHERE purchase_order_id IS NOT NULL;
CREATE INDEX receipt_transfer_idx ON receipt (transfer_order_id)
    WHERE transfer_order_id IS NOT NULL;
CREATE INDEX receipt_line_purchase_idx ON receipt_line (purchase_order_line_id)
    WHERE purchase_order_line_id IS NOT NULL;
CREATE INDEX receipt_line_purchase_release_idx ON receipt_line (purchase_order_line_release_id)
    WHERE purchase_order_line_release_id IS NOT NULL;
CREATE INDEX receipt_line_transfer_idx ON receipt_line (transfer_order_line_id)
    WHERE transfer_order_line_id IS NOT NULL;
CREATE INDEX allocation_line_origin_idx ON allocation_line (origin_receipt_line_id)
    WHERE origin_receipt_line_id IS NOT NULL;
CREATE INDEX inventory_work_operation_idx ON inventory (work_order_operation_id)
    WHERE work_order_operation_id IS NOT NULL;
CREATE INDEX production_execution_operation_work_idx
    ON production_execution_operation (work_order_operation_id);
CREATE INDEX mrp_firm_planned_order_purchase_idx
    ON mrp_firm_planned_order (converted_purchase_order_id)
    WHERE converted_purchase_order_id IS NOT NULL;
CREATE INDEX mrp_firm_planned_order_work_idx ON mrp_firm_planned_order (converted_work_order_id)
    WHERE converted_work_order_id IS NOT NULL;
CREATE INDEX mrp_firm_planned_order_transfer_idx
    ON mrp_firm_planned_order (converted_transfer_order_id)
    WHERE converted_transfer_order_id IS NOT NULL;

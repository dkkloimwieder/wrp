-- Deletes the selection of select_items.sql after its orders and its stock.
UPDATE inventory SET bom_revision_id = NULL
    WHERE bom_revision_id IN (SELECT id FROM clear_revision);
-- The standard costs follow by CASCADE.
DELETE FROM item_source WHERE id IN (SELECT id FROM clear_source);
DELETE FROM item_planning_policy WHERE item_id IN (SELECT id FROM clear_item);
DELETE FROM sched_bom_operation_req_capability WHERE req_id IN (
    SELECT id FROM sched_bom_operation_resource_req
    WHERE bom_operation_id IN (SELECT id FROM clear_bom_operation));
DELETE FROM sched_bom_operation_resource_req
    WHERE bom_operation_id IN (SELECT id FROM clear_bom_operation);
DELETE FROM sched_bom_operation_policy
    WHERE bom_operation_id IN (SELECT id FROM clear_bom_operation);
DELETE FROM bom_operation_line WHERE id IN (SELECT id FROM clear_bom_line);
DELETE FROM bom_operation WHERE id IN (SELECT id FROM clear_bom_operation);
DELETE FROM bom_revision WHERE id IN (SELECT id FROM clear_revision);
DELETE FROM bom_site WHERE bom_id IN (SELECT id FROM clear_bom);
DELETE FROM bom_item WHERE bom_id IN (SELECT id FROM clear_bom)
    OR item_id IN (SELECT id FROM clear_item);
DELETE FROM bom WHERE id IN (SELECT id FROM clear_bom);
DELETE FROM item WHERE id IN (SELECT id FROM clear_item);

-- Check output references at the end of each statement, even when a
-- transaction defers other constraints. Keep the RESTRICT actions from 0007.
ALTER TABLE mrp_planned_order
    ALTER CONSTRAINT mrp_planned_order_mrp_run_id_fkey NOT DEFERRABLE;
ALTER TABLE mrp_requirement
    ALTER CONSTRAINT mrp_requirement_mrp_run_id_fkey NOT DEFERRABLE,
    ALTER CONSTRAINT mrp_requirement_mrp_run_id_parent_requirement_id_fkey NOT DEFERRABLE;
ALTER TABLE mrp_pegging
    ALTER CONSTRAINT mrp_pegging_mrp_run_id_fkey NOT DEFERRABLE,
    ALTER CONSTRAINT mrp_pegging_mrp_run_id_requirement_id_fkey NOT DEFERRABLE;
ALTER TABLE mrp_action_message
    ALTER CONSTRAINT mrp_action_message_mrp_run_id_fkey NOT DEFERRABLE;

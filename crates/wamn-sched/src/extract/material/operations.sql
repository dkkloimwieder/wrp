planned_operations AS (
             -- For expiry, each phantom leaf belongs to the step that uses the kit.
             SELECT r.id, b.bom_operation_id
             FROM needs r JOIN bom_operation_line b ON b.id = r.bom_operation_line_id
             WHERE r.demand_planned_order_id IS NOT NULL AND r.parent_requirement_id IS NULL
             UNION ALL
             SELECT child.id, parent.bom_operation_id
             FROM planned_operations parent JOIN needs child ON child.parent_requirement_id = parent.id
         )

WITH orders AS (
    SELECT p.* FROM mrp_planned_order p WHERE p.mrp_run_id=$1
    AND NOT EXISTS (SELECT FROM mrp_firm_planned_order f
        WHERE f.origin_run_id=p.mrp_run_id AND f.origin_planned_order_id=p.id)
)
SELECT id,order_type,item_id,site_location_id,demand_pool_id,quantity,
       projected_available_date AS day,false AS input,NULL::uuid AS operation
FROM orders
UNION ALL
SELECT p.id,p.order_type,r.item_id,r.site_location_id,r.demand_pool_id,r.required_qty,
       r.need_date,true,b.bom_operation_id
FROM mrp_requirement r JOIN orders p ON p.id=r.demand_planned_order_id AND p.mrp_run_id=r.mrp_run_id
LEFT JOIN bom_operation_line b ON b.id=r.bom_operation_line_id
WHERE NOT EXISTS (SELECT FROM mrp_requirement child WHERE child.parent_requirement_id=r.id AND child.mrp_run_id=r.mrp_run_id)
AND (r.uncovered_qty>0 OR EXISTS (SELECT FROM mrp_pegging g WHERE g.mrp_run_id=r.mrp_run_id AND g.requirement_id=r.id))
ORDER BY 1,8,3,4,5

-- Read actual operational quantities. The workload uses the base unit everywhere.
WITH operational (order_type, id, qty) AS (
    SELECT 'purchase', purchase_order_id, sum(ordered_quantity)
    FROM purchase_order_line GROUP BY purchase_order_id
    UNION ALL
    SELECT 'work', id, quantity FROM work_order
    UNION ALL
    SELECT 'transfer', transfer_order_id, sum(quantity)
    FROM transfer_order_line GROUP BY transfer_order_id
), converted AS (
    SELECT DISTINCT f.order_type, o.id, o.qty
    FROM mrp_firm_planned_order f JOIN operational o
      ON o.order_type = f.order_type AND o.id = coalesce(f.converted_purchase_order_id,
          f.converted_work_order_id, f.converted_transfer_order_id)
    WHERE f.origin_run_id = $1 AND f.status = 'converted'
), totals AS (
    SELECT t.order_type, count(p.id) planned, coalesce(sum(p.quantity), 0) qty1,
           (SELECT count(*) FROM converted c WHERE c.order_type = t.order_type) actual,
           (SELECT coalesce(sum(c.qty), 0) FROM converted c WHERE c.order_type = t.order_type) qty2
    FROM (VALUES ('purchase'), ('work'), ('transfer')) t(order_type)
    LEFT JOIN mrp_planned_order p ON p.order_type = t.order_type AND p.mrp_run_id = $1
    GROUP BY t.order_type
)
SELECT t.order_type, format('planned=%s qty=%s converted=%s qty=%s', planned, qty1, actual, qty2),
       planned = actual AND qty1 = qty2,
       (SELECT format('item=%s site=%s run1=(planned=%s qty=%s) firm=%s run2=(converted=%s qty=%L)',
                      i.number, l.number, p.id, p.quantity, f.id, c.id, c.qty)
        FROM mrp_planned_order p
        JOIN item i ON i.id = p.item_id JOIN location l ON l.id = p.site_location_id
        LEFT JOIN mrp_firm_planned_order f ON f.origin_run_id = p.mrp_run_id AND f.origin_planned_order_id = p.id
        LEFT JOIN converted c ON c.order_type = p.order_type AND c.id = coalesce(f.converted_purchase_order_id,
            f.converted_work_order_id, f.converted_transfer_order_id)
        WHERE p.mrp_run_id = $1 AND p.order_type = t.order_type
        ORDER BY (p.quantity IS DISTINCT FROM c.qty) DESC, p.id LIMIT 1)
FROM totals t ORDER BY t.order_type

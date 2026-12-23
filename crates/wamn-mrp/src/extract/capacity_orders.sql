SELECT CASE WHEN w.receipt_at IS NOT NULL AND bool_and(s.run_rate IS NOT NULL)
            THEN array_agg(DISTINCT s.work_center_id ORDER BY s.work_center_id) END AS centers
FROM jobs w LEFT JOIN steps s ON s.work_order_id = w.id
LEFT JOIN progress p USING (work_operation_id)
WHERE p.remaining > 0 OR (s.work_operation_id IS NULL AND w.quantity > w.built_quantity)
GROUP BY w.id, w.receipt_at
UNION ALL
SELECT CASE WHEN bool_and(o.run_rate IS NOT NULL)
            THEN array_agg(DISTINCT o.work_center_id ORDER BY o.work_center_id) END
FROM mrp_firm_planned_order f JOIN location l ON l.id = f.site_location_id
LEFT JOIN (bom_operation o JOIN bom_operation_status os ON os.id = o.status_id AND os.code = 'active')
       ON o.bom_revision_id = f.bom_revision_id
WHERE f.status = 'firmed' AND f.order_type = 'work' AND ($1 IS NULL OR l.subsidiary_id = $1)
  AND NOT EXISTS (SELECT 1 FROM mrp_firm_planned_order_load h WHERE h.firm_planned_order_id = f.id)
GROUP BY f.id

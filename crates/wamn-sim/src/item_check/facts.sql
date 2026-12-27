-- The present settings of items at sites, and the source that MRP prefers on the first day.
SELECT p.item_id, p.site_location_id, t.whole_units, p.planning_method, p.pool_isolated, p.lot_sizing_rule,
       p.safety_stock_qty, p.period_order_days, p.combine_days, s.source_type, s.max_order_qty,
       coalesce((SELECT bool_and(o.source_type = 'make') FROM item_source o
                 WHERE o.item_id = p.item_id AND o.site_location_id = p.site_location_id
                     AND o.active), false) AS only_made
FROM unnest($1::uuid[], $2::uuid[]) k(item_id, site_location_id)
JOIN item_planning_policy p USING (item_id, site_location_id)
JOIN item i ON i.id = p.item_id
JOIN unit_of_measure_type t ON t.id = i.uom_type_id
LEFT JOIN LATERAL (
    SELECT o.source_type, o.max_order_qty FROM item_source o
    WHERE o.item_id = p.item_id AND o.site_location_id = p.site_location_id AND o.active
        AND (o.effective_at IS NULL OR (o.effective_at AT TIME ZONE $4)::date <= $3)
        AND (o.expiration_at IS NULL OR $3 <= (o.expiration_at AT TIME ZONE $4)::date)
    ORDER BY o.priority, o.id LIMIT 1
) s ON true

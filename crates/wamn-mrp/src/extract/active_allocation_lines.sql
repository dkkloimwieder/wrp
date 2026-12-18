-- Shared by stock reservation and allocation matching. Bind $1 to snapshot_at.
-- The header status lookup has a code only. Line statuses have an active flag.
SELECT l.*, a.site_location_id,
       (l.quantity - l.consumed_quantity) * u.conversion_rate AS open_qty,
       u.uom_type_id = i.uom_type_id AS compatible_uom
FROM allocation_line l
JOIN allocation a ON a.id = l.allocation_id
JOIN allocation_status h ON h.id = a.status_id
JOIN allocation_line_status s ON s.id = l.status_id
JOIN item i ON i.id = l.item_id
JOIN unit_of_measure u ON u.id = l.uom_id
WHERE h.code = 'active' AND s.active AND l.quantity > l.consumed_quantity
  AND (a.expires_at IS NULL OR a.expires_at > $1)

-- Shared by extraction and posting. Bind $1 to the snapshot or posting time.
-- The header status lookup has a code only. Line statuses have an active flag.
-- Keep incompatible units visible. Decode the unrestricted numeric rate in
-- Rust so an unrepresentable rate can be reported against the line.
SELECT l.*, a.site_location_id,
       l.quantity - l.consumed_quantity AS remaining,
       trim_scale(u.conversion_rate)::text AS conversion_rate
FROM allocation_line l
JOIN allocation a ON a.id = l.allocation_id
JOIN allocation_status h ON h.id = a.status_id
JOIN allocation_line_status s ON s.id = l.status_id
JOIN item i ON i.id = l.item_id
LEFT JOIN unit_of_measure u ON u.id = l.uom_id AND u.uom_type_id = i.uom_type_id
WHERE h.code = 'active' AND s.active AND l.quantity > l.consumed_quantity
  AND (a.expires_at IS NULL OR a.expires_at > $1)

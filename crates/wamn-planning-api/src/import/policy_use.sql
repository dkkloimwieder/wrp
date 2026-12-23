-- Find one dependency of this item and site, regardless of the run horizon.
SELECT 'an open sales order'
FROM sales_order_line l
JOIN sales_order h ON h.id=l.sales_order_id
JOIN sales_order_status hs ON hs.id=h.status_id
JOIN sales_order_line_status ls ON ls.id=l.status_id
WHERE l.item_id=$1 AND h.site_location_id=$2 AND hs.open AND ls.open
UNION ALL
SELECT 'an open purchase order'
FROM purchase_order_line l
JOIN purchase_order h ON h.id=l.purchase_order_id
JOIN purchase_order_status hs ON hs.id=h.status_id
JOIN purchase_order_line_status ls ON ls.id=l.status_id
WHERE l.item_id=$1 AND h.site_location_id=$2 AND hs.open AND ls.open
UNION ALL
SELECT 'an open transfer order'
FROM transfer_order_line l
JOIN transfer_order h ON h.id=l.transfer_order_id
JOIN transfer_order_status hs ON hs.id=h.status_id
JOIN transfer_order_line_status ls ON ls.id=l.status_id
WHERE l.item_id=$1 AND $2 IN (h.src_site_location_id,h.dst_site_location_id) AND hs.open AND ls.open
UNION ALL
SELECT 'an open work order'
FROM work_order w JOIN work_order_status s ON s.id=w.status_id
WHERE w.item_id=$1 AND w.site_location_id=$2 AND s.open
UNION ALL
SELECT 'an open work order input'
FROM work_order_operation_line l
JOIN work_order_operation_line_status ls ON ls.id=l.status_id
JOIN work_order_operation_line_type t ON t.id=l.type_id
JOIN work_order_operation o ON o.id=l.work_order_operation_id
JOIN work_order_operation_status os ON os.id=o.status_id
JOIN work_order w ON w.id=o.work_order_id
JOIN work_order_status ws ON ws.id=w.status_id
WHERE l.item_id=$1 AND w.site_location_id=$2 AND t.code='input' AND ls.open AND os.open AND ws.open
UNION ALL
SELECT 'a firm planned order' FROM mrp_firm_planned_order
WHERE item_id=$1 AND site_location_id=$2 AND status='firmed'
UNION ALL
SELECT 'a firm planned order input'
FROM mrp_firm_planned_order_line l JOIN mrp_firm_planned_order f ON f.id=l.firm_planned_order_id
WHERE l.item_id=$1 AND l.site_location_id=$2 AND f.status='firmed'
UNION ALL
SELECT 'a demand forecast' FROM demand_forecast
WHERE item_id=$1 AND site_location_id=$2 AND quantity>0
UNION ALL
SELECT 'inventory' FROM inventory i JOIN location l ON l.id=i.location_id
WHERE i.item_id=$1 AND l.site_location_id=$2 AND NOT i.composite AND i.quantity>0
UNION ALL
SELECT 'an active transfer source' FROM item_source
WHERE item_id=$1 AND src_site_location_id=$2 AND active
UNION ALL
SELECT 'an active BOM input'
FROM bom_operation_line l
JOIN bom_operation_line_type t ON t.id=l.type_id
JOIN bom_operation_line_status ls ON ls.id=l.status_id
JOIN bom_operation o ON o.id=l.bom_operation_id
JOIN bom_operation_status os ON os.id=o.status_id
JOIN bom_revision r ON r.id=o.bom_revision_id
JOIN bom_revision_status rs ON rs.id=r.status_id
JOIN bom_site b ON b.bom_id=r.bom_id AND b.site_location_id=r.site_location_id
WHERE l.item_id=$1 AND r.site_location_id=$2 AND t.code='input' AND b.active
  AND ls.code='active' AND os.code='active' AND rs.code='active'
LIMIT 1

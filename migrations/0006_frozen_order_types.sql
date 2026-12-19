-- Check the route frozen on each order independently of later item_source edits.
-- Unlike a make source, a work order already has a selected BOM revision.
ALTER TABLE mrp_planned_order
    ADD CONSTRAINT mrp_planned_order_type_fields_check CHECK (
        (order_type = 'purchase' AND vendor_id IS NOT NULL
            AND bom_id IS NULL AND bom_revision_id IS NULL
            AND src_site_location_id IS NULL AND NOT intercompany)
        OR
        (order_type = 'work' AND bom_id IS NOT NULL AND bom_revision_id IS NOT NULL
            AND vendor_id IS NULL AND src_site_location_id IS NULL AND NOT intercompany)
        OR
        (order_type = 'transfer' AND src_site_location_id IS NOT NULL
            AND src_site_location_id <> site_location_id
            AND vendor_id IS NULL AND bom_id IS NULL AND bom_revision_id IS NULL)
    );

ALTER TABLE mrp_commitment
    ADD CONSTRAINT mrp_commitment_type_fields_check CHECK (
        (order_type = 'purchase' AND vendor_id IS NOT NULL
            AND bom_id IS NULL AND bom_revision_id IS NULL
            AND src_site_location_id IS NULL AND NOT intercompany)
        OR
        (order_type = 'work' AND bom_id IS NOT NULL AND bom_revision_id IS NOT NULL
            AND vendor_id IS NULL AND src_site_location_id IS NULL AND NOT intercompany)
        OR
        (order_type = 'transfer' AND src_site_location_id IS NOT NULL
            AND src_site_location_id <> site_location_id
            AND vendor_id IS NULL AND bom_id IS NULL AND bom_revision_id IS NULL)
    );

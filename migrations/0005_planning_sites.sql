-- Strengthen the location references in MRP section 3 using the same keys
-- as transfer_order in 0001. Only a site has location.id = site_location_id.
-- A NULL transfer origin remains valid for purchase and work orders.
ALTER TABLE location_calendar
    DROP CONSTRAINT location_calendar_site_location_id_fkey,
    ADD CONSTRAINT location_calendar_site_fk
        FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id);

ALTER TABLE item_planning_policy
    DROP CONSTRAINT item_planning_policy_site_location_id_fkey,
    ADD CONSTRAINT item_planning_policy_site_fk
        FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id);

ALTER TABLE item_source
    DROP CONSTRAINT item_source_site_location_id_fkey,
    DROP CONSTRAINT item_source_src_site_location_id_fkey,
    ADD CONSTRAINT item_source_site_fk
        FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
    ADD CONSTRAINT item_source_src_site_fk
        FOREIGN KEY (src_site_location_id, src_site_location_id) REFERENCES location(id, site_location_id);

ALTER TABLE demand_forecast
    DROP CONSTRAINT demand_forecast_site_location_id_fkey,
    ADD CONSTRAINT demand_forecast_site_fk
        FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id);

ALTER TABLE mrp_commitment
    DROP CONSTRAINT mrp_commitment_site_location_id_fkey,
    DROP CONSTRAINT mrp_commitment_src_site_location_id_fkey,
    ADD CONSTRAINT mrp_commitment_site_fk
        FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
    ADD CONSTRAINT mrp_commitment_src_site_fk
        FOREIGN KEY (src_site_location_id, src_site_location_id) REFERENCES location(id, site_location_id);

ALTER TABLE mrp_commitment_line
    DROP CONSTRAINT mrp_commitment_line_site_location_id_fkey,
    ADD CONSTRAINT mrp_commitment_line_site_fk
        FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id);

ALTER TABLE mrp_planned_order
    DROP CONSTRAINT mrp_planned_order_site_location_id_fkey,
    DROP CONSTRAINT mrp_planned_order_src_site_location_id_fkey,
    ADD CONSTRAINT mrp_planned_order_site_fk
        FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
    ADD CONSTRAINT mrp_planned_order_src_site_fk
        FOREIGN KEY (src_site_location_id, src_site_location_id) REFERENCES location(id, site_location_id);

ALTER TABLE mrp_requirement
    DROP CONSTRAINT mrp_requirement_site_location_id_fkey,
    ADD CONSTRAINT mrp_requirement_site_fk
        FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id);

ALTER TABLE mrp_action_message
    DROP CONSTRAINT mrp_action_message_site_location_id_fkey,
    ADD CONSTRAINT mrp_action_message_site_fk
        FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id);

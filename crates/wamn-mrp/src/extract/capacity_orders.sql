, outstanding AS (
    SELECT false AS firm, s.work_order_id AS id, s.receipt_date, s.subsidiary_id,
           s.work_operation_id AS operation_id, s.bom_operation_id, s.work_center_id, s.line_number, s.number,
           s.setup_time, s.run_rate, u.conversion_rate,
           u.uom_type_id <> s.uom_type_id OR wu.uom_type_id <> s.uom_type_id
               OR coalesce(p.bad_unit,false) AS bad_unit,
           p.target_base, p.remaining,
           p.remaining = p.target_base AND NOT EXISTS (
               SELECT FROM production_execution_operation e
               JOIN production_execution h ON h.id = e.production_execution_id
               WHERE e.work_order_operation_id = s.work_operation_id
                 AND h.ended_at IS NULL AND e.ended_at IS NULL AND e.started_at <= $2
           ) AS needs_setup
    FROM steps s LEFT JOIN progress p USING (work_operation_id)
    JOIN unit_of_measure u ON u.id = s.unit
    JOIN unit_of_measure wu ON wu.id = s.order_unit
    UNION ALL
    -- A firm order without bookings uses its own revision, even if the
    -- source no longer selects that revision for new lots. An order from a late lot
    -- has no bookings either.
    SELECT true, f.id, f.receipt_date, l.subsidiary_id, o.id, o.id, o.work_center_id,
           o.line_number, coalesce(o.number, f.id::text), o.setup_time, o.run_rate, 1, false,
           f.start_qty * coalesce((f.route_yields->'inputs'->>(array_position(ARRAY(SELECT jsonb_array_elements_text(f.route_yields->'ids')),o.id::text)-1))::numeric,100)/100, f.start_qty * coalesce((f.route_yields->'inputs'->>(array_position(ARRAY(SELECT jsonb_array_elements_text(f.route_yields->'ids')),o.id::text)-1))::numeric,100)/100, true
    FROM mrp_firm_planned_order f JOIN location l ON l.id = f.site_location_id
    LEFT JOIN (bom_operation o JOIN bom_operation_status os ON os.id = o.status_id AND os.code = 'active')
           ON o.bom_revision_id = f.bom_revision_id
    WHERE f.status = 'firmed' AND f.order_type = 'work'
      AND NOT (f.id = ANY($3))
)
-- Headers without steps have no progress row. Keep one unrated row for the warning.
SELECT firm, id, receipt_date, subsidiary_id, operation_id, bom_operation_id, work_center_id, number, bad_unit,
       coalesce(target_base, 0) AS target_base, coalesce(remaining, 0) AS remaining,
       coalesce(needs_setup, false) AS needs_setup, run_rate IS NOT NULL AS rated,
       CASE WHEN run_rate > 0 AND run_rate < 'Infinity' THEN run_rate * conversion_rate END AS rate,
       CASE WHEN setup_time IS NULL THEN 0
            WHEN setup_time >= 0 AND setup_time < 'Infinity' THEN setup_time END AS setup
FROM outstanding
WHERE bad_unit OR remaining > 0 OR operation_id IS NULL
ORDER BY firm, id, line_number

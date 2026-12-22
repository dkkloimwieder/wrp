-- Export one MRP run as JSON for scripts/render-plan/template.html.
-- The psql variable run selects a run ID. An empty value selects the latest published run.
WITH r AS (SELECT id FROM mrp_run WHERE CASE WHEN :'run' = '' THEN status = 'published' ELSE id::text = :'run' END ORDER BY admission_seq DESC LIMIT 1)
SELECT json_build_object(
 'run', (SELECT json_build_object('id', m.id, 'snapshot_at', m.snapshot_at, 'calc_horizon', m.calc_horizon_date,
     'planning_date', (m.snapshot_at AT TIME ZONE system_setting.timezone)::date)
   FROM mrp_run m JOIN r USING (id) CROSS JOIN system_setting),
 'planned', (SELECT coalesce(json_agg(json_build_object('id', p.id, 'item', i.number, 'site', l.number, 'type', p.order_type, 'trigger', p.trigger_type, 'qty', p.quantity,
     'release', p.release_date, 'required_release', p.required_release_date, 'receipt', p.receipt_date, 'available', p.available_date, 'projected', p.projected_available_date, 'past_due', p.past_due, 'src', sl.number) ORDER BY p.id), '[]'::json)
   FROM mrp_planned_order p JOIN r ON r.id=p.mrp_run_id JOIN item i ON i.id=p.item_id JOIN location l ON l.id=p.site_location_id LEFT JOIN location sl ON sl.id=p.src_site_location_id),
 'reqs', (SELECT coalesce(json_agg(json_build_object('id', q.id, 'item', i.number, 'site', l.number, 'need', q.need_date, 'qty', q.required_qty, 'uncovered', q.uncovered_qty, 'late_qty', q.covered_late_qty,
     'coverage', q.projected_coverage_date, 'at_risk', q.at_risk,
     'source', CASE WHEN q.demand_sales_order_line_id IS NOT NULL OR q.demand_sales_order_line_release_id IS NOT NULL THEN 'sale' WHEN q.demand_forecast_id IS NOT NULL THEN 'forecast'
        WHEN q.demand_planned_order_id IS NOT NULL THEN 'planned' WHEN q.demand_work_order_operation_line_id IS NOT NULL THEN 'work_order' WHEN q.demand_transfer_order_line_id IS NOT NULL THEN 'transfer_order' ELSE 'other' END,
     'label', coalesce(so.number || '-' || sol.line_number, 'F ' || q.demand_forecast_id::text),
     'parent_po', q.demand_planned_order_id) ORDER BY q.id), '[]'::json)
   FROM mrp_requirement q JOIN r ON r.id=q.mrp_run_id JOIN item i ON i.id=q.item_id JOIN location l ON l.id=q.site_location_id
   LEFT JOIN sales_order_line sol ON sol.id = coalesce(q.demand_sales_order_line_id, (SELECT sales_order_line_id FROM sales_order_line_release x WHERE x.id=q.demand_sales_order_line_release_id))
   LEFT JOIN sales_order so ON so.id = sol.sales_order_id),
 'pegs', (SELECT coalesce(json_agg(json_build_object('req', g.requirement_id, 'supply', g.supply_id, 'qty', g.pegged_qty,
     'avail', g.effective_avail_date, 'supply_uncertain', g.supply_uncertain, 'late', g.late) ORDER BY g.id), '[]'::json)
   FROM mrp_pegging g JOIN r ON r.id=g.mrp_run_id),
 'supplies', (SELECT coalesce(json_agg(json_build_object('id', s.id, 'type', s.supply_type, 'planned', s.planned_order_id,
      'item', coalesce(i.number, wi.number, pi.number, ti.number, fi.number, ii.number), 'site', coalesce(l.number, wl.number, pl.number, tl.number, fl.number, il.number),
      'label', coalesce(wo.number, po.number || '-' || pol.line_number, tro.number, f.order_type || ' ' || f.id, 'stock')) ORDER BY s.id), '[]'::json)
   FROM mrp_supply s JOIN r ON r.id=s.mrp_run_id LEFT JOIN item i ON i.id=s.item_id LEFT JOIN location l ON l.id=s.site_location_id
   LEFT JOIN work_order wo ON wo.id=s.work_order_id LEFT JOIN item wi ON wi.id=wo.item_id LEFT JOIN location wl ON wl.id=wo.site_location_id
   LEFT JOIN purchase_order_line pol ON pol.id=coalesce(s.purchase_order_line_id,(SELECT purchase_order_line_id FROM purchase_order_line_release x WHERE x.id=s.purchase_order_line_release_id))
   LEFT JOIN purchase_order po ON po.id=pol.purchase_order_id LEFT JOIN item pi ON pi.id=pol.item_id LEFT JOIN location pl ON pl.id=po.site_location_id
   LEFT JOIN transfer_order_line tol ON tol.id=s.transfer_order_line_id LEFT JOIN transfer_order tro ON tro.id=tol.transfer_order_id LEFT JOIN item ti ON ti.id=tol.item_id LEFT JOIN location tl ON tl.id=tro.dst_site_location_id
   LEFT JOIN mrp_firm_planned_order f ON f.id=s.firm_planned_order_id LEFT JOIN item fi ON fi.id=f.item_id LEFT JOIN location fl ON fl.id=f.site_location_id
   LEFT JOIN inventory inv ON inv.id=s.inventory_id LEFT JOIN item ii ON ii.id=inv.item_id
   LEFT JOIN location loc ON loc.id=inv.location_id LEFT JOIN location il ON il.id=loc.site_location_id),
 'actions', (SELECT coalesce(json_agg(json_build_object('type', a.action_type, 'item', i.number, 'site', l.number, 'supply', a.supply_id, 'req', a.requirement_id, 'date', a.scheduled_date, 'suggested', a.suggested_date, 'reason', a.reason) ORDER BY a.id), '[]'::json)
   FROM mrp_action_message a JOIN r ON r.id=a.mrp_run_id JOIN item i ON i.id=a.item_id JOIN location l ON l.id=a.site_location_id)
);

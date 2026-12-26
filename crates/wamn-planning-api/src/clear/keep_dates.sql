-- Copies the first dates of the firm orders from the runs, before the runs go. An order whose
-- run is already gone keeps its dates.
UPDATE mrp_firm_planned_order f SET first_need_date = d.need, refill_date = d.refill
FROM (
    SELECT o.id, min(r.need_date) AS need,
           min(m.suggested_date) FILTER (WHERE p.trigger_type = 'safety_stock_refill') AS refill
    FROM mrp_firm_planned_order o
    JOIN mrp_supply s ON s.mrp_run_id = o.origin_run_id
                     AND s.planned_order_id = o.origin_planned_order_id
    JOIN mrp_planned_order p ON p.mrp_run_id = s.mrp_run_id AND p.id = s.planned_order_id
    LEFT JOIN mrp_pegging g ON g.mrp_run_id = s.mrp_run_id AND g.supply_id = s.id
    LEFT JOIN mrp_requirement r ON r.mrp_run_id = g.mrp_run_id AND r.id = g.requirement_id
    LEFT JOIN mrp_action_message m ON m.mrp_run_id = s.mrp_run_id AND m.supply_id = s.id
                                  AND m.action_type = 'capacity_delay'
    GROUP BY o.id
) d WHERE d.id = f.id

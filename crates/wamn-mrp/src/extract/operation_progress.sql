-- Both schedulers supply one row per operation in steps. Aggregate all
-- completion quantities in base units before subtracting progress.
-- Operations process the units started, including scrap. Built units are good
-- units, so convert them first. Truncate, because the rest must not be too small.
-- Units lost before an operation never reach it. Units lost at this operation or later
-- count as processed. steps gives both numbers in the unit of the order. The two add up to
-- all lost units.
, amounts AS (
    SELECT s.work_operation_id, a.quantity_type, a.qty, a.source
    FROM steps s CROSS JOIN LATERAL (VALUES
        ('target', coalesce(s.target, s.start_qty),
         CASE WHEN s.target IS NULL THEN s.order_unit ELSE s.unit END),
        ('built', coalesce(trunc(s.built_quantity * (s.start_qty - s.scrapped_before - s.scrapped_from)
                                 / nullif(s.quantity, 0), 6),
                           s.built_quantity) + s.scrapped_from, s.order_unit)
    ) AS a(quantity_type, qty, source)
    UNION ALL
    -- Orders without scrap get no row here.
    SELECT work_operation_id, 'before', scrapped_before, order_unit FROM steps WHERE scrapped_before > 0
    UNION ALL
    SELECT s.work_operation_id, 'completed', e.completed_quantity, e.uom_id
    FROM steps s JOIN production_execution_operation e
      ON e.work_order_operation_id = s.work_operation_id
), converted AS (
    SELECT a.work_operation_id, a.quantity_type,
           CASE WHEN a.quantity_type = 'completed' AND a.source IS NOT NULL
                     AND u.uom_type_id <> s.uom_type_id THEN u.code END AS bad_execution_unit,
           CASE WHEN a.quantity_type <> 'completed' OR u.uom_type_id = s.uom_type_id
                THEN a.qty * u.conversion_rate END AS qty
    FROM amounts a JOIN steps s USING (work_operation_id)
    JOIN unit_of_measure u ON u.id = coalesce(a.source, s.unit)
), progress AS (
    SELECT work_operation_id,
           max(qty) FILTER (WHERE quantity_type = 'target') AS target_base,
           coalesce(max(qty) FILTER (WHERE quantity_type = 'before'), 0) AS before_base,
           coalesce(array_agg(bad_execution_unit ORDER BY bad_execution_unit)
               FILTER (WHERE bad_execution_unit IS NOT NULL), '{}') AS bad_execution_units,
           greatest(0, max(qty) FILTER (WHERE quantity_type = 'target')
               - coalesce(max(qty) FILTER (WHERE quantity_type = 'before'), 0)
               - greatest(max(qty) FILTER (WHERE quantity_type = 'built'),
                          sum(qty) FILTER (WHERE quantity_type = 'completed'))) AS remaining
    FROM converted GROUP BY work_operation_id
)

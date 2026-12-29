-- A group takes precedence even when empty. Only an absent group AND absent
-- direct resource allow one station with the work center's own calendars.
, stations AS (
    SELECT w.id AS work_center_id, w.number, NOT w.plan_capacity AS unlimited,
           coalesce(w.capacity_limit_pct, opt.override_pct, s.capacity_limit_pct) AS limit_pct,
           -- Only published work can still use a station that is now inactive.
           r.active IS NOT FALSE AS available,
           CASE WHEN r.active OR opt.published AND r.id IS NOT NULL THEN r.id END AS resource_id,
           CASE WHEN r.active OR opt.published AND r.id IS NOT NULL THEN ARRAY[r.shift_calendar_id]
                WHEN g.id IS NULL AND r.id IS NULL THEN ARRAY(
                    SELECT shift_calendar_id FROM work_center_shift_calendar
                    WHERE work_center_id = w.id ORDER BY shift_calendar_id
                )
           END AS station
    FROM work_center w
    CROSS JOIN system_setting s
    LEFT JOIN sched_resource_group g ON g.work_center_id = w.id
    LEFT JOIN sched_resource_group_member m ON m.group_id = g.id
    LEFT JOIN sched_resource r ON r.id = m.resource_id
        OR (g.id IS NULL AND r.work_center_id = w.id)
    CROSS JOIN capacity_options opt
    WHERE opt.centers IS NULL OR w.id = ANY(opt.centers)
), bindings AS (
    -- Expand each distinct combination of calendars just once.
    SELECT DISTINCT station, c.id AS shift_calendar_id
    FROM stations JOIN shift_calendar c ON c.id = ANY(station) AND c.active
)

//! Random plants, with every rule recalculated in SQL from the stored rows.

use super::*;
use std::collections::BTreeMap;

/// Dates and rules that do not use the code under test.
const RULES: &str = "
    CREATE FUNCTION local_day(t timestamptz) RETURNS date LANGUAGE sql STABLE AS
        $$ SELECT (t AT TIME ZONE timezone)::date FROM system_setting $$;
    CREATE FUNCTION local_time(t timestamp) RETURNS timestamptz LANGUAGE sql STABLE AS
        $$ SELECT t AT TIME ZONE timezone FROM system_setting $$;
    CREATE FUNCTION opens(site uuid, d date) RETURNS boolean LANGUAGE sql STABLE AS
        $$ SELECT coalesce(
               (SELECT e.working_day FROM calendar_exception e WHERE e.calendar_id = c.id AND e.exception_date = d),
               substr(reverse(c.workday_mask::integer::bit(7)::text), extract(isodow FROM d)::integer, 1) = '1')
           FROM location_calendar l JOIN calendar c ON c.id = l.calendar_id WHERE l.site_location_id = site $$;
    CREATE FUNCTION open_day(site uuid, other uuid, d date, n integer) RETURNS date LANGUAGE sql STABLE AS
        $$ SELECT s::date FROM generate_series(d, d + 30, interval '1 day') s
           WHERE opens(site, s::date) AND opens(other, s::date) ORDER BY s OFFSET n LIMIT 1 $$;
    CREATE FUNCTION open_from(site uuid, other uuid, t timestamptz) RETURNS timestamptz LANGUAGE sql STABLE AS
        $$ SELECT greatest(t, local_time(open_day(site, other, local_day(t), 0)::timestamp)) $$;
    CREATE FUNCTION cutoff(site uuid, d date) RETURNS timestamptz LANGUAGE sql STABLE AS
        $$ SELECT local_time(d + coalesce((SELECT receiving_cutoff_time FROM sched_site_policy
                                           WHERE site_location_id = site), time '00:00')) $$;
    -- A firm order keeps the working days between its receipt and its availability.
    CREATE FUNCTION usable(site uuid, part uuid, firm uuid, t timestamptz) RETURNS timestamptz LANGUAGE sql STABLE AS
        $$ SELECT greatest(t, cutoff(site, CASE WHEN days = 0 THEN open_day(site, site, local_day(t), 0)
                                                ELSE open_day(site, site, local_day(t) + 1, days - 1) END))
           FROM (SELECT coalesce(
               (SELECT (SELECT count(*) FROM generate_series(1, f.available_date - f.receipt_date) n
                        WHERE opens(site, f.receipt_date + n)
                          AND f.receipt_date + n > open_day(site, site, f.receipt_date, 0))
                FROM mrp_firm_planned_order f WHERE f.id = firm)::integer,
               (SELECT gr_processing_days FROM item_planning_policy
                WHERE item_id = part AND site_location_id = site), 0) AS days) p $$;
";

/// One row for each transfer whose stored times differ from the rules, and counts of the cases.
const CHECK: &str = "
    WITH run AS (SELECT * FROM sched_run WHERE id = $1),
    finish AS (
        SELECT o.planned_order_id, o.id AS order_id, max(s.scheduled_end_at) AS finish,
               bool_and(s.status = 'scheduled') AS scheduled
        FROM sched_order o JOIN sched_operation_schedule s ON s.sched_order_id = o.id
        WHERE o.sched_run_id = $1 GROUP BY o.id
    ), supply AS (
        SELECT s.id, s.supply_type, f.planned_order_id AS made, f.finish, f.scheduled, f.order_id, t.id AS transfer_id
        FROM mrp_supply s JOIN run ON run.mrp_run_id = s.mrp_run_id
        LEFT JOIN mrp_firm_planned_order c ON c.origin_planned_order_id = s.planned_order_id
        LEFT JOIN transfer_order_line l ON l.transfer_order_id = c.converted_transfer_order_id
        LEFT JOIN finish f ON f.planned_order_id = s.planned_order_id
        LEFT JOIN sched_transfer t ON t.sched_run_id = $1 AND (
            t.planned_order_id = s.planned_order_id OR t.firm_planned_order_id = c.id OR t.transfer_order_line_id = l.id)
    ), pegs AS (
        SELECT owner.transfer_id AS target, r.demand_planned_order_id, u.*, u.transfer_id AS source,
               from_transfer.arrival_at,
               CASE WHEN u.made IS NOT NULL THEN usable(r.site_location_id, r.item_id, NULL, u.finish)
                    WHEN u.transfer_id IS NOT NULL THEN usable(r.site_location_id, r.item_id, from_transfer.firm_planned_order_id, from_transfer.arrival_at)
                    ELSE cutoff(r.site_location_id, p.effective_avail_date) END AS ready
        FROM mrp_requirement r JOIN run ON run.mrp_run_id = r.mrp_run_id
        JOIN mrp_pegging p ON p.requirement_id = r.id
        JOIN supply u ON u.id = p.supply_id
        LEFT JOIN supply owner ON owner.id = r.enables_supply_id
        LEFT JOIN sched_transfer from_transfer ON from_transfer.id = u.transfer_id
    ), needs AS (
        SELECT t.id, greatest(run.snapshot_at, t.planned_dispatch_at, max(p.ready)) AS ready,
               max(p.ready) AS supplied, bool_or(p.source IS NOT NULL) AS chained,
               coalesce(bool_or(p.made IS NOT NULL AND NOT p.scheduled
                                OR p.source IS NOT NULL AND p.arrival_at IS NULL), false) AS blocked,
               (array_agg(p.finish ORDER BY p.finish DESC) FILTER (WHERE p.finish IS NOT NULL))[1] AS last_finish
        FROM sched_transfer t CROSS JOIN run LEFT JOIN pegs p ON p.target = t.id
        WHERE t.sched_run_id = $1 GROUP BY t.id, run.snapshot_at
    ), uses AS (
        SELECT p.source AS id, min(s.scheduled_start_at) AS first_start, bool_or(s.scheduled_start_at < t.available_at) AS early
        FROM pegs p JOIN finish f ON f.planned_order_id = p.demand_planned_order_id
        JOIN sched_operation_schedule s ON s.sched_order_id = f.order_id
        JOIN sched_transfer t ON t.id = p.source GROUP BY p.source
    ), expected AS (
        SELECT t.*, n.blocked, n.chained, n.supplied, n.last_finish, u.first_start, u.early, d.dispatch, days.n AS days
        FROM sched_transfer t JOIN needs n USING (id) LEFT JOIN uses u USING (id)
        LEFT JOIN mrp_planned_order p ON p.id = t.planned_order_id
        LEFT JOIN mrp_firm_planned_order f ON f.id = t.firm_planned_order_id
        CROSS JOIN LATERAL (SELECT local_day(t.due_at) - local_day(t.planned_dispatch_at)) days(n)
        CROSS JOIN LATERAL (SELECT open_from(t.src_site_location_id,
            CASE WHEN days.n = 0 THEN t.dst_site_location_id ELSE t.src_site_location_id END, n.ready)) d(dispatch)
    ), checked AS (
        SELECT e.*, open_from(e.dst_site_location_id, e.dst_site_location_id,
                              local_time((e.dispatch AT TIME ZONE run.planning_timezone) + make_interval(days => e.days))) AS arrival
        FROM expected e CROSS JOIN run
    )
    SELECT c.durable_key,
           CASE WHEN c.blocked THEN c.status = 'unscheduled' AND c.status_reason = 'predecessor_unscheduled'
                ELSE c.status = 'scheduled' AND c.dispatch_at = c.dispatch AND c.arrival_at = c.arrival
                     AND c.available_at = usable(c.dst_site_location_id, c.item_id, c.firm_planned_order_id, c.arrival)
                     AND c.late_s = greatest(0, extract(epoch FROM c.arrival - c.due_at))
                     AND c.early IS NOT TRUE
                     AND a.scheduled_end_at IS NOT DISTINCT FROM c.last_finish
                     AND b.scheduled_start_at IS NOT DISTINCT FROM c.first_start END IS TRUE AS valid,
           concat_ws(',', CASE WHEN c.blocked THEN 'blocked' END, CASE WHEN c.late_s > 0 THEN 'late' END,
               CASE WHEN c.chained THEN 'chained' END, CASE WHEN c.days = 0 THEN 'same day' END,
               CASE WHEN c.supplied > c.planned_dispatch_at THEN 'delayed' END,
               CASE WHEN c.dispatch_at > greatest(c.supplied, c.planned_dispatch_at) THEN 'closed' END,
               CASE WHEN c.available_at > c.arrival_at THEN 'processing' END,
               CASE WHEN c.firm_planned_order_id IS NOT NULL THEN 'firm' END,
               CASE WHEN c.transfer_order_line_id IS NOT NULL THEN 'line' END,
               CASE WHEN (c.arrival_at - c.dispatch_at) - make_interval(days => c.days) = interval '1 hour' THEN 'clock' END
           ) AS cases
    FROM checked c
    LEFT JOIN sched_operation_schedule a ON a.id = c.supplying_operation_schedule_id
    LEFT JOIN sched_operation_schedule b ON b.id = c.receiving_operation_schedule_id
    ORDER BY c.durable_key";

struct Draw(u32);

impl Draw {
    fn below(&mut self, end: i32) -> Result<i32> {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        Ok(i32::try_from(self.0 >> 8)? % end)
    }
}

async fn processing(f: &Fixture, item: Uuid, days: i32) -> Result<()> {
    let policy = Policy {
        gr_processing_days: days,
        ..Policy::default()
    };
    Ok(f.policy(item, policy).await?)
}

/// Makes an item at the site, usually late.
async fn make(f: &Fixture, label: &str, item: Uuid, hours: i32) -> Result<Bom> {
    let bom = f.bom(&format!("{label}-route"), item).await?;
    f.make(item, bom, 1).await?;
    takes(&f.pool, bom.operation, hours).await?;
    Ok(bom)
}

/// Production and assembly at one site, without a transfer.
async fn local_chain(f: &Fixture, n: i32, draw: &mut Draw) -> Result<()> {
    let label = format!("local-{n}");
    let part = f.item(&format!("{label}-part")).await?;
    make(f, &format!("{label}-part"), part, 1 + draw.below(90)?).await?;
    let whole = f.item(&label).await?;
    let bom = make(f, &label, whole, 1 + draw.below(20)?).await?;
    f.component(bom, 1, part, 1, 100).await?;
    let sale = f.sales_order(&label).await?;
    f.sales_line(sale, 1, whole, 1, 0, 15 + draw.below(40)?)
        .await?;
    Ok(())
}

/// A part that crosses one or two borders before a sale or an assembly.
async fn transfer_chain(sites: &[Fixture; 3], n: i32, draw: &mut Draw) -> Result<()> {
    let label = format!("moved-{n}");
    let first = usize::try_from(draw.below(3)?)?;
    let origin = &sites[first];
    let part = origin.item(&label).await?;
    processing(origin, part, draw.below(3)?).await?;
    match draw.below(8)? {
        0 => {
            origin.buy(part, draw.below(12)?).await?;
            origin.stock(&label, part, 1).await?;
        }
        1 | 2 => {
            origin.buy(part, 2 + draw.below(40)?).await?;
        }
        3 if draw.below(2)? == 0 => {
            make(origin, &label, part, 9000).await?;
        }
        _ => {
            make(origin, &label, part, 1 + draw.below(140)?).await?;
        }
    }
    let mut last = origin;
    for hop in 1..=1 + usize::try_from(draw.below(2)?)? {
        let next = &sites[(first + hop) % 3];
        processing(next, part, draw.below(3)?).await?;
        next.transfer(part, last.site.id, draw.below(5)?).await?;
        last = next;
    }
    let need = 25 + draw.below(35)?;
    let sale = last.sales_order(&label).await?;
    let sold = if draw.below(3)? == 0 {
        part
    } else {
        let whole = last.item(&format!("{label}-whole")).await?;
        let bom = make(last, &format!("{label}-whole"), whole, 1 + draw.below(20)?).await?;
        last.component(bom, 1, part, 1, 100).await?;
        whole
    };
    last.sales_line(sale, 1, sold, 1, 0, need).await?;
    Ok(())
}

type Times = BTreeMap<(String, i32), (Option<DateTime<Utc>>, Option<DateTime<Utc>>)>;

async fn local_times(pool: &PgPool, run: Uuid) -> Result<Times> {
    type Row = (String, i32, Option<DateTime<Utc>>, Option<DateTime<Utc>>);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT o.durable_key, s.line_number, s.scheduled_start_at, s.scheduled_end_at
         FROM sched_order o JOIN sched_operation_schedule s ON s.sched_order_id = o.id
         WHERE o.sched_run_id = $1 AND o.durable_key LIKE '%:test-local-%'",
    )
    .bind(run)
    .fetch_all(pool)
    .await?;
    let times = rows
        .into_iter()
        .map(|(key, line, start, end)| ((key, line), (start, end)));
    Ok(times.collect())
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_15_random_plants_follow_every_rule(pool: PgPool) -> Result<()> {
    let first = Fixture::new(pool.clone()).await?;
    // The clock goes back by an hour on Day 41.
    sqlx::raw_sql("UPDATE system_setting SET timezone = 'Africa/Casablanca'")
        .execute(&pool)
        .await?;
    sqlx::raw_sql(RULES).execute(&pool).await?;
    let mut sites = [first.clone(), first.clone(), first.clone()];
    sites[1].site = first.site("five", first.site.subsidiary, 31).await?;
    sites[2].site = first
        .site("four", first.site.subsidiary, 0b110_1010)
        .await?;
    for (f, code) in sites.iter().zip(["one", "two", "three"]) {
        machine(f, code).await?;
    }
    SchedFixture { base: &sites[1] }
        .site_policy("08:30:00".parse()?)
        .await?;
    let mut local = first.clone();
    local.site = first.site("local", first.site.subsidiary, 127).await?;
    machine(&local, "local").await?;
    let mut draw = Draw(0x309_0002);

    // Without a transfer, the snapshot and the result have none.
    for n in 0..8 {
        local_chain(&local, n, &mut draw).await?;
    }
    let mut options = options(mrp(&pool).await?);
    // CHECK calculates each trip from its MRP pegs.
    options.extract.supply_links = Some(sched_core::shared::SupplyLinks::Fixed);
    options.extract.horizon_end_at = at(90);
    let data = extract(&pool, &options.extract).await?;
    assert_eq!(
        (
            data.snapshot.transfers.len(),
            data.snapshot.local_days.len()
        ),
        (0, 0)
    );
    let outcome = run(&pool, &options).await?;
    assert_eq!(
        (outcome.counts.transfers, outcome.counts.late_transfers),
        (0, 0)
    );
    let alone = local_times(&pool, outcome.run_id).await?;
    assert_eq!(alone.len(), 16);
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM sched_transfer")
        .fetch_one(&pool)
        .await?;
    assert_eq!(stored, 0);

    for n in 0..60 {
        transfer_chain(&sites, n, &mut draw).await?;
        if n % 6 == 0 {
            closed(&sites[usize::try_from(draw.below(3)?)?], &[10 + n]).await?;
        }
    }
    options.extract.mrp_run_id = Some(mrp(&pool).await?);
    for n in 0..8 {
        closed(&sites[usize::try_from(draw.below(3)?)?], &[12 + 5 * n]).await?;
    }
    let mut cases = BTreeMap::<String, u32>::new();
    for round in 0..3 {
        for (capacity, days) in [
            (CapacityMode::Infinite, 0),
            (CapacityMode::Infinite, 5),
            (CapacityMode::Finite, -1),
        ] {
            options.extract.capacity_mode = capacity;
            options.extract.max_days_early = days;
            let outcome = run(&pool, &options).await?;
            if capacity == CapacityMode::Infinite && days == 0 {
                assert_eq!(local_times(&pool, outcome.run_id).await?, alone);
            }
            let rows: Vec<(String, bool, String)> = sqlx::query_as(CHECK)
                .bind(outcome.run_id)
                .fetch_all(&pool)
                .await?;
            assert!(rows.len() >= 60);
            assert_eq!(outcome.counts.transfers, u64::try_from(rows.len())?);
            let wrong: Vec<_> = rows.iter().filter(|row| !row.1).collect();
            assert!(
                wrong.is_empty(),
                "round {round}, {capacity:?}, {days}: {wrong:#?}"
            );
            for case in rows.iter().flat_map(|row| row.2.split(',')) {
                *cases.entry(case.to_owned()).or_default() += 1;
            }
        }
        // Firm a part of the transfers, then convert a part of the firm ones.
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT t.planned_order_id FROM sched_transfer t
             WHERE t.planned_order_id IS NOT NULL
               AND NOT EXISTS (SELECT FROM mrp_firm_planned_order c WHERE c.origin_planned_order_id = t.planned_order_id)
             GROUP BY t.planned_order_id, t.durable_key ORDER BY t.durable_key",
        )
        .fetch_all(&pool)
        .await?;
        for id in ids.into_iter().step_by(4) {
            let firm = firm_planned_order(&pool, id).await?;
            if draw.below(2)? == 0 {
                convert_firm_planned_order(&pool, firm.id).await?;
            }
        }
    }
    for case in [
        "blocked",
        "late",
        "chained",
        "same day",
        "delayed",
        "closed",
        "processing",
        "firm",
        "line",
        "clock",
    ] {
        assert!(
            cases.get(case).is_some_and(|n| *n >= 3),
            "too few {case}: {cases:?}"
        );
    }
    Ok(())
}

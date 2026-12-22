mod common;

use sqlx::PgPool;
use wamn_mrp::test_util::flow;
use wamn_mrp::{ExtractOptions, extract};

#[sqlx::test(migrations = "../../migrations")]
async fn plan_firm_convert_and_replan_three_families(pool: PgPool) -> Result<(), wamn_mrp::Error> {
    let report = flow::run(&pool, 3, flow::Workload::Pipeline).await?;

    for letter in 'a'..='f' {
        assert!(
            report
                .checks
                .get(&letter)
                .is_some_and(|check| check.cases.is_empty()),
            "check {letter} failed or missing\n{}",
            report.details
        );
    }
    let data = extract(&pool, &ExtractOptions::new(common::snapshot_at())).await?;
    let estimated = data
        .snapshot
        .sources
        .iter()
        .filter(|s| s.lead_time_fixed_days.is_some() && s.lead_time_per_unit_days.is_some())
        .count();
    assert_eq!(estimated, 6, "each family needs two estimated make sources");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn replan_four_families_with_multiple_sources_and_lot_limits(
    pool: PgPool,
) -> Result<(), wamn_mrp::Error> {
    let report = flow::run(&pool, 4, flow::Workload::Mixed).await?;
    // Shortages use the first pegged need. Refill checks here occur on D0 or
    // a depot need day. A Friday receipt can serve a weekend check. For D0
    // releases, all possible M1 checks precede D40 and M4's V2 checks precede
    // D7, the first day V can deliver.
    let (vendors, backup, last_v, first_v2, v2_lots, m2, m3):
        (Vec<String>, bool, i32, i32, bool, bool, bool) = sqlx::query_as(
        "WITH purchases AS (
             SELECT i.number AS item, v.number AS vendor, p.quantity, p.release_date,
                    CASE WHEN p.trigger_type = 'mrp_shortage' THEN min(r.need_date)
                         WHEN p.release_date = $1::date THEN $1
                         ELSE (SELECT min(d.need_date) FROM mrp_requirement d
                               WHERE d.mrp_run_id = p.mrp_run_id AND d.item_id = p.item_id
                                 AND d.site_location_id = p.site_location_id
                                 AND d.need_date >= p.receipt_date) END - $1 AS day
             FROM mrp_planned_order p JOIN mrp_run run ON run.id = p.mrp_run_id
             JOIN item i ON i.id = p.item_id JOIN vendor v ON v.id = p.vendor_id
             JOIN mrp_supply s ON (s.mrp_run_id, s.planned_order_id) = (p.mrp_run_id, p.id)
             LEFT JOIN mrp_pegging g ON (g.mrp_run_id, g.supply_id) = (s.mrp_run_id, s.id)
             LEFT JOIN mrp_requirement r ON (r.mrp_run_id, r.id) = (g.mrp_run_id, g.requirement_id)
             WHERE run.admission_seq = 1 AND p.order_type = 'purchase'
             GROUP BY p.id, i.number, v.number
         )
         SELECT array_agg(DISTINCT vendor ORDER BY vendor) FILTER (WHERE item = 'M4'),
                bool_and(vendor = 'V' OR day < 7) FILTER (WHERE item = 'M4'),
                max(day) FILTER (WHERE item = 'M1' AND vendor = 'V'),
                min(day) FILTER (WHERE item = 'M1' AND vendor = 'V2'),
                bool_and(quantity >= 6 AND quantity % 2 = 0) FILTER (WHERE item = 'M1' AND vendor = 'V2'),
                bool_and(quantity BETWEEN 10 AND 20) FILTER (WHERE item = 'M2'),
                bool_and(release_date >= $1 + 3) FILTER (WHERE item = 'M3')
         FROM purchases",
    )
    .bind(common::snapshot_at().date_naive())
    .fetch_one(&pool)
    .await?;
    assert_eq!(vendors, ["V", "V2"], "M4 vendors");
    assert!(backup, "M4 uses V2 when V can deliver on time");
    assert!(last_v <= 39, "M1 uses V on day {last_v}");
    assert!(first_v2 >= 40, "M1 uses V2 on day {first_v2}");
    assert!(v2_lots, "M1 needs even V2 lots of at least 6");
    assert!(m2, "M2 purchase outside 10 to 20 units");
    assert!(m3, "M3 purchase release before day 3");

    // A Thursday or Friday start crosses the weekend.
    let (sizes, durations): (bool, bool) = sqlx::query_as(
        "SELECT bool_and(quantity BETWEEN 2 AND 9),
                bool_and((extract(isodow FROM release_date), receipt_date - release_date)
                         IN ((1, 2), (2, 2), (3, 2), (4, 4), (5, 4)))
         FROM mrp_planned_order p JOIN mrp_run run ON run.id = p.mrp_run_id
         WHERE run.admission_seq = 1 AND p.order_type = 'work'",
    )
    .fetch_one(&pool)
    .await?;
    assert!(sizes, "work lot outside 2 to 9 units");
    assert!(durations, "work lot must take two plant working days");
    assert!(
        report.checks.keys().copied().eq('a'..='f'),
        "{}",
        report.details
    );
    assert!(report.passed, "{}", report.details);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn check_c_counts_all_three_excess_messages_on_converted_orders(
    pool: PgPool,
) -> Result<(), wamn_mrp::Error> {
    // Give three converted work orders one message each before publication freezes the run.
    sqlx::raw_sql(
        "CREATE FUNCTION add_excess_messages() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             INSERT INTO mrp_action_message
                 (id, mrp_run_id, item_id, site_location_id, demand_pool_id, supply_id, action_type, reason)
             SELECT uuidv7(), NEW.id, f.item_id, f.site_location_id, f.demand_pool_id, s.id,
                    CASE row_number() OVER (ORDER BY s.id)
                        WHEN 1 THEN 'cancel' WHEN 2 THEN 'decrease_qty' ELSE 'excess_within_horizon'
                    END, 'test check c'
             FROM mrp_supply s JOIN mrp_firm_planned_order f ON f.converted_work_order_id = s.work_order_id
             WHERE s.mrp_run_id = NEW.id ORDER BY s.id LIMIT 3;
             RETURN NEW;
         END $$;
         CREATE TRIGGER add_excess_messages BEFORE UPDATE OF status ON mrp_run
         FOR EACH ROW WHEN (NEW.status = 'published') EXECUTE FUNCTION add_excess_messages()",
    )
    .execute(&pool)
    .await?;
    let report = flow::run(&pool, 1, flow::Workload::Pipeline).await?;
    assert_eq!(report.checks[&'c'].failures(), 3, "{}", report.details);
    Ok(())
}

mod common;

use common::manufacturing::Bom;
use common::planning::{LotLimits, Policy};
use common::{Fixture, at, snapshot_at};
use mrp_core::fixture::day;
use mrp_core::{
    Calendar, ExtKey, LotSizingRule, PlanningMethod, PlanningSnapshot, SafetyStockPolicy,
    SourceType, plan, qty, validate,
};
use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_mrp::{ExtractOptions, RunOptions, RunType, extract, run};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn key(id: Uuid) -> ExtKey {
    ExtKey(id.to_string())
}

fn options() -> ExtractOptions {
    ExtractOptions::new(snapshot_at())
}

#[sqlx::test(migrations = "../../migrations")]
async fn source_priority_defaults_to_one_and_rejects_zero(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let source = f.buy(f.item("gear").await?, 2).await?;
    let priority: i32 = sqlx::query_scalar("SELECT priority FROM item_source WHERE id = $1")
        .bind(source)
        .fetch_one(&pool)
        .await?;
    assert_eq!(priority, 1);
    let error = sqlx::query("UPDATE item_source SET priority = 0 WHERE id = $1")
        .bind(source)
        .execute(&pool)
        .await
        .unwrap_err();
    assert_eq!(
        error.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("23514")
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn extraction_reads_source_priority(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let source = f.buy(f.item("gear").await?, 2).await?;
    sqlx::query("UPDATE item_source SET priority = 7 WHERE id = $1")
        .bind(source)
        .execute(&pool)
        .await?;
    let snapshot = extract(&pool, &options()).await?.snapshot;
    assert_eq!(snapshot.sources[0].priority, 7);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn control_read_requires_both_transaction_settings(pool: PgPool) -> TestResult {
    // Expose the counter only under the required settings. PostgreSQL
    // evaluates this view inside the transaction opened by extract().
    sqlx::raw_sql(
        "UPDATE mrp_planning_control SET last_firming_seq = 4294967301;
         ALTER TABLE mrp_planning_control RENAME TO actual_control;
         CREATE VIEW mrp_planning_control AS
         SELECT * FROM actual_control
         WHERE current_setting('transaction_isolation') = 'repeatable read'
           AND current_setting('transaction_read_only') = 'on';",
    )
    .execute(&pool)
    .await?;
    let data = extract(&pool, &options()).await?;
    assert_eq!(data.base_firming_seq, 4_294_967_301);
    assert!(data.warnings.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn planning_timezone_defines_day_zero(pool: PgPool) -> TestResult {
    let opts = options();
    assert_eq!(opts.forecast_scenario, "baseline");
    let utc = extract(&pool, &opts).await?.snapshot;
    assert_eq!(utc.snapshot_date, day(0));
    assert_eq!(utc.display_horizon_date, day(180));
    assert_eq!(utc.calc_horizon_date, day(180));
    wamn_mrp::set_planning_timezone(&pool, "America/Chicago").await?;
    let local = extract(&pool, &opts).await?.snapshot;
    assert_eq!(local.snapshot_date, day(-1));
    assert_eq!(local.display_horizon_date, day(179));
    for invalid in ["No/Such_Zone", "+03:00"] {
        let error = wamn_mrp::set_planning_timezone(&pool, invalid)
            .await
            .err()
            .ok_or("accepted invalid timezone")?;
        assert!(error.is_invalid_timezone());
        assert!(error.to_string().contains(invalid));
    }
    assert_eq!(extract(&pool, &opts).await?.snapshot, local);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn extraction_identifies_an_invalid_stored_timezone(pool: PgPool) -> TestResult {
    sqlx::query("UPDATE system_setting SET timezone = 'No/Such_Zone'")
        .execute(&pool)
        .await?;
    let error = extract(&pool, &options())
        .await
        .err()
        .ok_or("extraction accepted an invalid stored timezone")?;
    assert!(error.is_invalid_timezone(), "{error}");
    assert!(error.to_string().contains("No/Such_Zone"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn two_level_bom_counts_processing_and_holidays(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    sqlx::query("UPDATE calendar SET workday_mask = 31 WHERE id = $1")
        .bind(f.site.calendar)
        .execute(&pool)
        .await?;
    let finished = f.item("finished").await?;
    let sub = f.item("sub").await?;
    let part = f.item("part").await?;
    let top = f.bom("top", finished).await?;
    let bottom = f.bom("bottom", sub).await?;
    f.component(top, 1, sub, 1, 100).await?;
    f.component(bottom, 1, part, 1, 100).await?;
    f.make(finished, top, 5).await?;
    f.make(sub, bottom, 3).await?;
    f.policy(
        part,
        Policy {
            gr_processing_days: 1,
            ..Policy::default()
        },
    )
    .await?;
    f.buy(part, 10).await?;

    let mut opts = options();
    opts.display_horizon_days = 7;
    // Monday Jan 12 plus 5 + 3 + 10 + 1 = 19 working days. Three
    // full weeks and four weekdays end on Friday Feb 6 (Day 32).
    let first = extract(&pool, &opts).await?.snapshot;
    assert_eq!(first.display_horizon_date, day(7));
    // A need on Saturday or Sunday still requires the Monday release.
    // Starting one day later would make the lot available on Day 35.
    assert_eq!(first.calc_horizon_date, day(34));
    assert_eq!(
        Calendar::new(&first.calendars[0]).add_working_days(day(7), 19)?,
        day(32)
    );
    let result = plan(&first)?;
    assert!(result.planned_orders.is_empty());
    assert!(result.requirements.is_empty());
    assert!(result.peggings.is_empty());
    assert!(result.actions.is_empty());

    sqlx::query(
        "INSERT INTO calendar_exception (calendar_id, exception_date, working_day)
                 VALUES ($1, $2, false)",
    )
    .bind(f.site.calendar)
    .bind(day(14))
    .execute(&pool)
    .await?;
    // Closing Monday Jan 19 pushes day 19 across the weekend to Feb 9.
    let holiday = extract(&pool, &opts).await?.snapshot;
    assert_eq!(holiday.calc_horizon_date, day(35));
    assert_eq!(
        Calendar::new(&holiday.calendars[0]).add_working_days(day(7), 19)?,
        holiday.calc_horizon_date
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn transfer_follows_vendor_lead_with_elapsed_transit(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    let vendor_calendar = f.calendar("weekdays", 31).await?;
    let mut origin = f.clone();
    origin.site = f.site("origin", f.site.subsidiary, 127).await?;
    origin.vendor = f.vendor("supplier", Some(vendor_calendar)).await?;
    origin.policy(item, Policy::default()).await?;
    let buy = origin
        .buy_with_limits(
            item,
            4,
            LotLimits {
                min: 3.into(),
                max: Some(18.into()),
                multiple: Some(3.into()),
            },
        )
        .await?;
    sqlx::query("UPDATE item_source SET effective_at = $2, expiration_at = $3 WHERE id = $1")
        .bind(buy)
        .bind(at(0))
        .bind(at(20))
        .execute(&pool)
        .await?;
    let transfer = f.transfer(item, origin.site.id, 2).await?;
    let disabled = f.buy(item, 200).await?;
    sqlx::query("UPDATE item_source SET active = false WHERE id = $1")
        .bind(disabled)
        .execute(&pool)
        .await?;

    wamn_mrp::set_planning_timezone(&pool, "America/Chicago").await?;
    let opts = ExtractOptions {
        display_horizon_days: 8,
        scope_subsidiary_id: Some(f.site.subsidiary),
        ..options()
    };
    let data = extract(&pool, &opts).await?;
    let s = &data.snapshot;
    assert_eq!(s.common_pool_id, key(f.demand_pool));
    assert_eq!(s.scope_subsidiary_id, Some(key(f.site.subsidiary)));
    assert_eq!(s.sites.len(), 2);
    assert!(
        s.sites
            .iter()
            .any(|site| site.site_location_id == key(origin.site.id)
                && site.subsidiary_id == key(origin.site.subsidiary)
                && site.calendar_id == key(origin.site.calendar))
    );
    assert_eq!(s.sources.len(), 2);
    let supplier = s
        .sources
        .iter()
        .find(|r| r.id == key(buy))
        .ok_or("missing buy")?;
    assert_eq!(supplier.source_type, SourceType::Buy);
    assert_eq!(supplier.vendor_id, Some(key(origin.vendor)));
    assert_eq!(supplier.vendor_calendar_id, Some(key(vendor_calendar)));
    assert_eq!(supplier.effective_date, Some(day(-1)));
    assert_eq!(supplier.expiration_date, Some(day(19)));
    assert_eq!(supplier.min_order_qty, 3.into());
    assert_eq!(supplier.max_order_qty, Some(18.into()));
    assert_eq!(supplier.order_multiple, Some(3.into()));
    assert_eq!(supplier.parent_stock_rate, None);
    let inbound = s
        .sources
        .iter()
        .find(|r| r.id == key(transfer))
        .ok_or("missing transfer")?;
    assert_eq!(inbound.source_type, SourceType::Transfer);
    assert_eq!(inbound.src_site_location_id, Some(key(origin.site.id)));
    assert_eq!(inbound.site_location_id, key(f.site.id));
    // Monday procurement completes Friday and transit ends Sunday.
    // Tuesday procurement completes the next Monday, so needs through
    // Tuesday (Day 15) still require procurement by the display boundary.
    assert_eq!(s.display_horizon_date, day(7));
    assert_eq!(s.calc_horizon_date, day(15));
    validate(s)?;
    assert_eq!(data, extract(&pool, &opts).await?);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn inactive_vendor_calendar_falls_back_to_destination(pool: PgPool) -> TestResult {
    let mut f = Fixture::new(pool.clone()).await?;
    let weekdays = f.calendar("weekdays", 31).await?;
    f.vendor = f.vendor("supplier", Some(weekdays)).await?;
    let item = f.item("gear").await?;
    f.buy(item, 6).await?;
    sqlx::query("UPDATE calendar SET active = false WHERE id = $1")
        .bind(weekdays)
        .execute(&pool)
        .await?;

    let s = extract(&pool, &options()).await?.snapshot;
    validate(&s)?;
    assert_eq!(s.sources[0].vendor_calendar_id, None);
    // The destination works every day, so a Monday release arrives on Sunday.
    let calendars = mrp_core::schedule::CalendarIndex::new(&s)?;
    assert_eq!(
        calendars.for_source(&s.sources[0])?.attainable_day(0)?,
        day(6)
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn non_inventory_phantom_uses_family_base_unit(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let kit = f.item("kit").await?;
    sqlx::query(
        "UPDATE item SET stock_uom_id = NULL,
                type_id = (SELECT id FROM item_type WHERE code = 'non_inventory')
         WHERE id = $1",
    )
    .bind(kit)
    .execute(&pool)
    .await?;
    f.policy(
        kit,
        Policy {
            phantom: true,
            ..Policy::default()
        },
    )
    .await?;
    let part = f.item("part").await?;
    f.buy(part, 2).await?;
    let bom = f.bom("kit-bom", kit).await?;
    f.component(bom, 1, part, 2, 100).await?;
    let make = f.make(kit, bom, 0).await?;

    let s = extract(&pool, &options()).await?.snapshot;
    let source = s
        .sources
        .iter()
        .find(|r| r.id == key(make))
        .ok_or("missing kit source")?;
    assert_eq!(source.parent_stock_rate, Some(Decimal::ONE));
    assert_eq!(source.bom_revision_id, Some(key(bom.revision)));
    assert_eq!(s.boms[0].components[0].component_item_id, key(part));
    assert!(plan(&s)?.planned_orders.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn shared_revision_preserves_parent_and_line_units(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let mut cases = f.clone();
    cases.uom = f.case;
    let kit = cases.item("kit").await?;
    let single = f.item("single").await?;
    let bolts = f.item("bolts").await?;
    let plate = f.item("plate").await?;
    f.policy(
        kit,
        Policy {
            phantom: true,
            pool_isolated: true,
            ..Policy::default()
        },
    )
    .await?;
    f.policy(
        plate,
        Policy {
            requires_engineering_def: true,
            ..Policy::default()
        },
    )
    .await?;
    f.buy(bolts, 4).await?;
    let bom = f.bom("kit-bom", kit).await?;
    sqlx::query("INSERT INTO bom_item (bom_id, item_id) VALUES ($1, $2)")
        .bind(bom.id)
        .bind(single)
        .execute(&pool)
        .await?;
    let make = f.make(kit, bom, 1).await?;
    f.make(single, bom, 2).await?;
    sqlx::query("UPDATE item_source SET bom_revision_id = NULL WHERE id = $1")
        .bind(make)
        .execute(&pool)
        .await?;
    let each = f
        .component(bom, 20, plate, 3, Decimal::new(95_238_095, 6))
        .await?;
    let case = cases
        .component(bom, 10, bolts, 2, Decimal::new(90_909_091, 6))
        .await?;
    let output = f.component(bom, 30, plate, 1, 100).await?;
    sqlx::query(
        "UPDATE bom_operation_line SET requirement_id = NULL,
                 type_id = (SELECT id FROM bom_operation_line_type WHERE code = 'output')
                 WHERE id = $1",
    )
    .bind(output)
    .execute(&pool)
    .await?;

    let s = extract(&pool, &options()).await?.snapshot;
    validate(&s)?;
    assert_eq!(s, extract(&pool, &options()).await?.snapshot);
    let policy = s
        .policies
        .iter()
        .find(|p| p.item_id == key(kit))
        .ok_or("missing kit policy")?;
    assert!(policy.phantom && policy.pool_isolated);
    assert!(
        s.policies
            .iter()
            .any(|p| p.item_id == key(plate) && p.requires_engineering_def)
    );
    let parent = s
        .sources
        .iter()
        .find(|r| r.id == key(make))
        .ok_or("missing kit source")?;
    assert_eq!(parent.source_type, SourceType::Make);
    assert_eq!(parent.bom_id, Some(key(bom.id)));
    assert_eq!(parent.bom_revision_id, Some(key(bom.revision)));
    assert_eq!(parent.parent_stock_rate, Some(12.into()));
    assert!(s.sources.iter().any(|r| r.item_id == key(single)
        && r.bom_revision_id == Some(key(bom.revision))
        && r.parent_stock_rate == Some(1.into())));
    assert_eq!(s.boms.len(), 1);
    let revision = &s.boms[0];
    assert_eq!(revision.id, key(bom.revision));
    assert_eq!(revision.site_location_id, key(f.site.id));
    assert_eq!(revision.components.len(), 2);
    let first = &revision.components[0];
    assert_eq!(first.bom_operation_line_id, key(case));
    assert_eq!(first.component_item_id, key(bolts));
    assert_eq!(first.quantity_per_unit, 2.into());
    assert_eq!(first.comp_rate, 12.into());
    assert_eq!(first.component_yield_pct, Decimal::new(90_909_091, 6));
    let second = &revision.components[1];
    assert_eq!(second.bom_operation_line_id, key(each));
    assert_eq!(second.component_item_id, key(plate));
    assert_eq!(second.quantity_per_unit, 3.into());
    assert_eq!(second.comp_rate, 1.into());
    assert_eq!(second.component_yield_pct, Decimal::new(95_238_095, 6));
    // 24 kits are two parent stock units. Each needs two cases of
    // bolts plus 10% scrap and three individual plates plus 5% scrap.
    for (line, gross) in [(first, Decimal::new(528, 1)), (second, Decimal::new(63, 1))] {
        assert_eq!(
            qty::component_requirement(
                24.into(),
                line.quantity_per_unit,
                line.comp_rate,
                parent.parent_stock_rate.ok_or("missing stock rate")?,
                line.component_yield_pct,
            )?,
            gross
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn policy_quantities_are_already_in_base_units(pool: PgPool) -> TestResult {
    let mut f = Fixture::new(pool.clone()).await?;
    f.uom = f.case;
    let part = f.item("part").await?;
    f.buy(part, 2).await?;
    sqlx::query(
        "UPDATE item_planning_policy SET planning_method = 'rop', lot_sizing_rule = 'min_max',
         fixed_order_qty = 12, period_order_days = 4, safety_stock_qty = 6,
         safety_stock_policy = 'hard', reorder_point_qty = 15, max_stock_qty = 30,
         planning_time_fence_days = 8, reschedule_in_dampener_days = 2,
         reschedule_out_dampener_days = 3, forecast_consume_back_days = 5,
         forecast_consume_fwd_days = 9 WHERE item_id = $1",
    )
    .bind(part)
    .execute(&pool)
    .await?;
    let s = extract(&pool, &options()).await?.snapshot;
    validate(&s)?;
    let p = &s.policies[0];
    assert_eq!(p.durable_key, "test-part\0test-site");
    assert_eq!(p.planning_method, PlanningMethod::Rop);
    assert_eq!(p.lot_sizing_rule, LotSizingRule::MinMax);
    assert_eq!(p.fixed_order_qty, Some(12.into()));
    assert_eq!(p.period_order_days, Some(4));
    assert_eq!(p.safety_stock_qty, 6.into());
    assert_eq!(p.safety_stock_policy, SafetyStockPolicy::Hard);
    assert_eq!(p.reorder_point_qty, Some(15.into()));
    assert_eq!(p.max_stock_qty, Some(30.into()));
    assert_eq!(p.planning_time_fence_days, 8);
    assert_eq!(p.reschedule_in_dampener_days, 2);
    assert_eq!(p.reschedule_out_dampener_days, 3);
    assert_eq!(p.forecast_consume_back_days, 5);
    assert_eq!(p.forecast_consume_fwd_days, 9);
    Ok(())
}

async fn make_route(pool: &PgPool) -> sqlx::Result<Bom> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("assembly").await?;
    let bom = f.bom("assembly-bom", item).await?;
    f.make(item, bom, 5).await?;
    Ok(bom)
}

fn assert_missing_route(s: &PlanningSnapshot) {
    assert_eq!(s.sources.len(), 1);
    assert_eq!(s.sources[0].bom_revision_id, None);
    assert!(s.boms.is_empty());
    assert!(validate(s).is_err_and(|e| e.is_missing_route()));
}

#[sqlx::test(migrations = "../../migrations")]
async fn duration_uses_the_union_of_weekly_shifts_per_work_center(pool: PgPool) -> TestResult {
    make_route(&pool).await?;
    sqlx::raw_sql(
        "UPDATE calendar SET workday_mask = 31;
         INSERT INTO work_center (site_location_id, number, name, type_id, status_id)
         SELECT site_location_id, n, n, type_id, status_id
         FROM work_center CROSS JOIN (VALUES ('press'), ('mill')) AS centers(n);
         UPDATE bom_operation SET setup_time = 900.000009, run_rate = 4;
         INSERT INTO bom_operation (bom_revision_id, line_number, number, type_id, status_id,
                                    work_center_id, optional, setup_time, run_rate)
         SELECT o.bom_revision_id, v.line, v.n, o.type_id, o.status_id,
                c.id, true, v.setup, v.rate
         FROM bom_operation o CROSS JOIN (VALUES (20, 'press', NULL, 8),
                                                  (30, 'mill', 1800, 256)) v(line, n, setup, rate)
         JOIN work_center c ON c.number = v.n;
         INSERT INTO shift_calendar (id, code, name)
         VALUES (uuidv7(), 'shared', 'Shared'), (uuidv7(), 'extra', 'Extra');
         INSERT INTO work_center_shift_calendar
         SELECT c.id, s.id FROM work_center c CROSS JOIN shift_calendar s
         WHERE s.code = 'shared' OR c.number = 'mill';
         INSERT INTO shift_calendar_window
         SELECT uuidv7(), id, 6, '22:00', '02:00', NULL FROM shift_calendar WHERE code = 'shared';
         INSERT INTO shift_calendar_window
         SELECT uuidv7(), id, 0, '01:00', NULL, 7200 FROM shift_calendar WHERE code = 'shared';
         INSERT INTO shift_calendar_window
         SELECT uuidv7(), id, 0, '02:00', '08:00', NULL FROM shift_calendar WHERE code = 'extra';",
    )
    .execute(&pool)
    .await?;
    let snapshot = extract(&pool, &options()).await?.snapshot;
    let source = &snapshot.sources[0];
    // Sunday 22 to Monday 03 gives 5 h/week, or 3600 s/day over five site days.
    // The mill extends to Monday 08 for 10 h/week, or 7200 s/day.
    // Setup = 900.000009/3600 + 0 + 1800/7200 = 0.5000000025 days.
    // Per unit = 1/4 + 1/8 + 1/512 = 0.376953125 days.
    assert_eq!(source.lead_time_fixed_days, Some("0.5000000025".parse()?));
    assert_eq!(source.lead_time_per_unit_days, Some("0.376953125".parse()?));
    assert_eq!(source.lead_time_days, 5);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn duration_falls_back_for_the_whole_revision_with_a_missing_rate(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("motor").await?;
    let bom = f.bom("motor", item).await?;
    f.make(item, bom, 5).await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, item, 10, 0, 15).await?;
    let before = extract(&pool, &options()).await?.snapshot;
    assert_eq!(before.sources[0].operation_ids, [key(bom.operation)]);
    let original_plan = plan(&before)?;
    assert_eq!(original_plan.planned_orders.len(), 1);

    sqlx::raw_sql(
        "INSERT INTO shift_calendar VALUES (uuidv7(), 'all', 'All', true);
         INSERT INTO work_center_shift_calendar
         SELECT c.id, s.id FROM work_center c CROSS JOIN shift_calendar s;
         INSERT INTO shift_calendar_window
         SELECT uuidv7(), id, 0, '00:00', '00:00', NULL FROM shift_calendar;
         UPDATE bom_operation SET run_rate = 10;
         INSERT INTO bom_operation (bom_revision_id, line_number, number, type_id, status_id,
                                    work_center_id, run_rate)
         SELECT bom_revision_id, 20, 'finish', type_id, status_id, work_center_id, 20
         FROM bom_operation;",
    )
    .execute(&pool)
    .await?;
    let rated = extract(&pool, &options()).await?.snapshot;
    assert_eq!(rated.sources[0].lead_time_fixed_days, Some(Decimal::ZERO));
    // One 24-hour shift spread over seven site days, at 10 and 20 units/hour.
    assert_eq!(
        rated.sources[0].lead_time_per_unit_days,
        Some("0.04375".parse()?)
    );
    let finish = sqlx::query_scalar(
        "UPDATE bom_operation SET run_rate = NULL WHERE number = 'finish' RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    let after = extract(&pool, &options()).await?.snapshot;
    assert_eq!(after.sources[0].lead_time_fixed_days, None);
    assert_eq!(after.sources[0].lead_time_per_unit_days, None);
    let mut expected = before;
    expected.sources[0].operation_ids.push(key(finish));
    assert_eq!(after, expected);
    assert_eq!(plan(&after)?, original_plan);
    let number: String =
        sqlx::query_scalar("UPDATE bom_operation SET run_rate = 0 WHERE id = $1 RETURNING number")
            .bind(bom.operation)
            .fetch_one(&pool)
            .await?;
    assert_duration_error(&pool, &number, f.site.work_center, "run_rate").await
}

async fn assert_duration_error(
    pool: &PgPool,
    number: &str,
    center: Uuid,
    reason: &str,
) -> TestResult {
    let opts = RunOptions {
        extract: options(),
        run_type: RunType::Simulation,
        snapshot_uri: None,
    };
    let error = run(pool, &opts)
        .await
        .err()
        .ok_or("accepted invalid duration")?;
    assert!(error.is_invalid_duration(), "{error}");
    let message = error.to_string();
    assert!(message.contains(number), "{message}");
    assert!(message.contains(&center.to_string()), "{message}");
    assert!(message.contains(reason), "{message}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn duration_rejects_invalid_rates_and_setup_times(pool: PgPool) -> TestResult {
    make_route(&pool).await?;
    for (rate, setup, field) in [
        ("0", "0", "run_rate"),
        ("-1", "0", "run_rate"),
        ("NaN", "0", "run_rate"),
        ("Infinity", "0", "run_rate"),
        ("1", "-1", "setup_time"),
        ("1", "NaN", "setup_time"),
        ("1", "Infinity", "setup_time"),
    ] {
        let (number, center): (String, Uuid) = sqlx::query_as(
            "UPDATE bom_operation SET run_rate = $1::text::numeric, setup_time = $2::text::numeric
             RETURNING number, work_center_id",
        )
        .bind(rate)
        .bind(setup)
        .fetch_one(&pool)
        .await?;
        assert_duration_error(&pool, &number, center, field).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn duration_requires_an_active_shift_calendar_with_working_time(pool: PgPool) -> TestResult {
    make_route(&pool).await?;
    let (number, center): (String, Uuid) =
        sqlx::query_as("UPDATE bom_operation SET run_rate = 1 RETURNING number, work_center_id")
            .fetch_one(&pool)
            .await?;
    assert_duration_error(&pool, &number, center, "no shift calendar").await?;
    sqlx::raw_sql(
        "INSERT INTO shift_calendar VALUES (uuidv7(), 'off', 'Off', false);
         INSERT INTO work_center_shift_calendar
         SELECT c.id, s.id FROM work_center c CROSS JOIN shift_calendar s;",
    )
    .execute(&pool)
    .await?;
    assert_duration_error(&pool, &number, center, "no shift calendar").await?;
    sqlx::query("UPDATE shift_calendar SET active = true")
        .execute(&pool)
        .await?;
    assert_duration_error(&pool, &number, center, "zero weekly seconds of work").await
}

#[sqlx::test(migrations = "../../migrations")]
async fn ineligible_item_has_no_revision(pool: PgPool) -> TestResult {
    let bom = make_route(&pool).await?;
    sqlx::query("DELETE FROM bom_item WHERE bom_id = $1")
        .bind(bom.id)
        .execute(&pool)
        .await?;
    assert_missing_route(&extract(&pool, &options()).await?.snapshot);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn inactive_site_approval_has_no_revision(pool: PgPool) -> TestResult {
    let bom = make_route(&pool).await?;
    sqlx::query("UPDATE bom_site SET active = false WHERE bom_id = $1")
        .bind(bom.id)
        .execute(&pool)
        .await?;
    assert_missing_route(&extract(&pool, &options()).await?.snapshot);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn two_site_revisions_require_an_explicit_choice(pool: PgPool) -> TestResult {
    let bom = make_route(&pool).await?;
    sqlx::query(
        "INSERT INTO bom_revision (bom_id, site_location_id, revision, number, status_id)
                 SELECT bom_id, site_location_id, 'B', 'second', status_id
                 FROM bom_revision WHERE id = $1",
    )
    .bind(bom.revision)
    .execute(&pool)
    .await?;
    let pinned = extract(&pool, &options()).await?.snapshot;
    validate(&pinned)?;
    assert_eq!(pinned.boms.len(), 1);
    assert_eq!(pinned.boms[0].id, key(bom.revision));
    sqlx::query("UPDATE item_source SET bom_revision_id = NULL")
        .execute(&pool)
        .await?;
    assert_missing_route(&extract(&pool, &options()).await?.snapshot);
    // The second revision overlaps only the last day of the extension.
    sqlx::query("UPDATE bom_revision SET effective_at = $1 WHERE revision = 'B'")
        .bind(at(185))
        .execute(&pool)
        .await?;
    assert_missing_route(&extract(&pool, &options()).await?.snapshot);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn revision_must_cover_both_ends_of_extended_interval(pool: PgPool) -> TestResult {
    make_route(&pool).await?;
    wamn_mrp::set_planning_timezone(&pool, "America/Chicago").await?;
    let opts = options();
    // Local Day 0 is Sunday (offset -1), and the horizon is offset 184.
    for (start, end, valid) in [(0, 185, true), (0, 184, false), (1, 185, false)] {
        sqlx::query("UPDATE bom_revision SET effective_at = $1, expiration_at = $2")
            .bind(at(start))
            .bind(at(end))
            .execute(&pool)
            .await?;
        let s = extract(&pool, &opts).await?.snapshot;
        if valid {
            assert_eq!(s.calc_horizon_date, day(184));
            validate(&s)?;
        } else {
            assert_missing_route(&s);
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn ambiguous_revision_is_excluded_before_cycle_detection(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("assembly").await?;
    let bom = f.bom("assembly-bom", item).await?;
    f.component(bom, 1, item, 1, 100).await?;
    let make = f.make(item, bom, 5).await?;
    sqlx::query("UPDATE item_source SET bom_revision_id = NULL WHERE id = $1")
        .bind(make)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE bom_revision SET effective_at = $2 WHERE id = $1")
        .bind(bom.revision)
        .bind(at(0))
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO bom_revision (bom_id, site_location_id, revision, number, status_id, effective_at)
         SELECT bom_id, site_location_id, 'B', 'second', status_id, $2
         FROM bom_revision WHERE id = $1",
    )
    .bind(bom.revision)
    .bind(at(1))
    .execute(&pool)
    .await?;
    assert_missing_route(&extract(&pool, &options()).await?.snapshot);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn cycle_cannot_have_a_finite_horizon(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("loop").await?;
    let bom = f.bom("cycle", item).await?;
    f.component(bom, 1, item, 1, 100).await?;
    f.make(item, bom, 2).await?;
    assert!(
        extract(&pool, &options())
            .await
            .is_err_and(|e| e.is_invalid_horizon())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn site_without_assignment_has_no_implicit_calendar(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    sqlx::query("DELETE FROM location_calendar WHERE site_location_id = $1")
        .bind(f.site.id)
        .execute(&pool)
        .await?;
    assert!(
        extract(&pool, &options())
            .await
            .is_err_and(|e| e.is_missing_calendar())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn incompatible_component_unit_is_an_error(pool: PgPool) -> TestResult {
    let mut f = Fixture::new(pool.clone()).await?;
    let item = f.item("assembly").await?;
    let input = f.item("wire").await?;
    let bom = f.bom("routing", item).await?;
    f.make(item, bom, 2).await?;
    (f.uom, _) = f.units("length").await?;
    f.component(bom, 1, input, 2, 100).await?;
    assert!(
        extract(&pool, &options())
            .await
            .is_err_and(|e| e.is_wrong_uom())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn expired_and_future_sources_do_not_extend_the_current_route(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    let old = f.buy(item, 365).await?;
    f.buy(item, 3).await?;
    let future = f.buy(item, 400).await?;
    sqlx::query("UPDATE item_source SET expiration_at = $2 WHERE id = $1")
        .bind(old)
        .bind(at(-1))
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE item_source SET effective_at = $2 WHERE id = $1")
        .bind(future)
        .bind(at(184))
        .execute(&pool)
        .await?;
    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(s.calc_horizon_date, day(183));
    assert_eq!(s.sources.len(), 3);
    validate(&s)?;
    Ok(())
}

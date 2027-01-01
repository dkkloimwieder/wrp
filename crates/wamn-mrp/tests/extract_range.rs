//! Extraction on an open connection, with other policy settings and a longer read range.

mod common;

use chrono::{DateTime, Days, NaiveDate, Utc};
use common::{Fixture, at};
use mrp_core::fixture::day;
use mrp_core::{
    CapacityDay, DemandRef, ExtKey, PlanningSnapshot, SourceType,
    horizon::{calculation_horizon, calculation_horizons},
    plan, window,
};
use rust_decimal::Decimal;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;
use wamn_mrp::{CombineDays, ExtractOptions, RunOptions, RunType, extract, extract_on};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const DISPLAY: u32 = 20;

// Work center hours for the made items, with closed days far after the first horizon.
async fn shifts(pool: &PgPool) -> sqlx::Result<()> {
    sqlx::raw_sql(
        "INSERT INTO shift_calendar VALUES (uuidv7(),'day','Day');
         INSERT INTO work_center_shift_calendar
             SELECT w.id,c.id FROM work_center w CROSS JOIN shift_calendar c;
         INSERT INTO shift_calendar_window SELECT uuidv7(),id,d,'06:00','22:00',NULL
             FROM shift_calendar CROSS JOIN generate_series(0,4) d;
         INSERT INTO shift_calendar_exception (id,shift_calendar_id,start_at,end_at,available)
             SELECT uuidv7(),id,timestamptz '2026-01-07T00:00Z' + make_interval(days => 17*n),
                    timestamptz '2026-01-07T15:00Z' + make_interval(days => 17*n),n % 3 = 0
             FROM shift_calendar CROSS JOIN generate_series(0,40) n;
         UPDATE bom_operation SET run_rate=7,setup_time=0.25;
         UPDATE system_setting SET plan_capacity=true;",
    )
    .execute(pool)
    .await?;
    Ok(())
}

// Moves the validity of a source to the given planning days.
async fn valid(
    pool: &PgPool,
    source: Uuid,
    from: Option<i32>,
    to: Option<i32>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE item_source SET effective_at = $2::date::timestamp AT TIME ZONE s.timezone,
             expiration_at = $3::date::timestamp AT TIME ZONE s.timezone
         FROM system_setting s WHERE id = $1",
    )
    .bind(source)
    .bind(from.map(day))
    .bind(to.map(day))
    .execute(pool)
    .await?;
    Ok(())
}

// A factory whose sources, calendars and demand change during the next year.
async fn factory(pool: &PgPool) -> TestResult<Fixture> {
    let f = Fixture::new(pool.clone()).await?;
    let gear = f.item("gear").await?;
    let part = f.item("part").await?;
    let kit = f.item("kit").await?;
    let bolt = f.item("bolt").await?;
    let wire = f.item("wire").await?;

    let bom = f.bom("gear", gear).await?;
    f.component(bom, 1, part, 2, 100).await?;
    f.make(gear, bom, 3).await?;
    // The second supplier is slower. Its start extends the horizon.
    valid(pool, f.buy(part, 5).await?, None, Some(120)).await?;
    valid(pool, f.buy(part, 30).await?, Some(121), None).await?;
    // The company starts to make this item later. Only then are bolts needed.
    valid(pool, f.buy(kit, 4).await?, None, Some(200)).await?;
    let bom = f.bom("kit", kit).await?;
    f.component(bom, 1, bolt, 6, 100).await?;
    valid(pool, f.make(kit, bom, 2).await?, Some(201), None).await?;
    f.buy(bolt, 9).await?;
    // Nobody sells this item for nine days.
    valid(pool, f.buy(wire, 2).await?, None, Some(90)).await?;
    valid(pool, f.buy(wire, 2).await?, Some(100), None).await?;
    shifts(pool).await?;
    sqlx::query(
        "INSERT INTO calendar_exception (calendar_id, exception_date, working_day)
         SELECT $1, $2 + 11 * n, false FROM generate_series(0, 40) n",
    )
    .bind(f.site.calendar)
    .bind(day(3))
    .execute(pool)
    .await?;

    sqlx::query(
        "UPDATE item_planning_policy SET forecast_consume_back_days = 6,
             forecast_consume_fwd_days = 4, combine_days = 3 WHERE item_id <> $1",
    )
    .bind(bolt)
    .execute(pool)
    .await?;
    f.stock("gears", gear, 12).await?;
    f.stock("parts", part, 7).await?;
    for (item, first) in [(gear, -20), (part, 8), (kit, 0)] {
        for week in 0..60 {
            f.forecast(item, "baseline", 3 + week % 4, first + 7 * week)
                .await?;
        }
    }
    f.forecast(gear, "other", 500, 9).await?;
    let mut order = f.clone();
    for (n, item) in [gear, part, kit, bolt, wire].into_iter().enumerate() {
        let number = i32::try_from(n)?;
        let sale = order.sales_order(&format!("sale-{n}")).await?;
        for line in 0..45 {
            // Every fourth line is shipped, and every sixth line only in part.
            let shipped = if line % 4 == 0 {
                5
            } else if line % 6 == 1 {
                2
            } else {
                0
            };
            order.order_status = if shipped == 5 { "closed" } else { "open" };
            order
                .sales_line(sale, line + 1, item, 5, shipped, line * 9 - 15 + number)
                .await?;
        }
        order.order_status = "open";
    }
    // The receipt date of this purchase passes during the year.
    let purchase = f.purchase_order("po").await?;
    f.purchase_line(purchase, 1, part, 40, 0, 30).await?;
    Ok(f)
}

async fn midnight(db: &mut PgConnection, date: NaiveDate) -> sqlx::Result<DateTime<Utc>> {
    sqlx::query_scalar("SELECT $1::date::timestamp AT TIME ZONE timezone FROM system_setting")
        .bind(date)
        .fetch_one(db)
        .await
}

fn options(snapshot_at: DateTime<Utc>) -> ExtractOptions {
    ExtractOptions {
        display_horizon_days: DISPLAY,
        ..ExtractOptions::new(snapshot_at)
    }
}

// Gives a long snapshot the dates and the demand of one planning day.
fn move_to(long: &PlanningSnapshot, today: NaiveDate) -> TestResult<PlanningSnapshot> {
    let mut snapshot = long.clone();
    snapshot.snapshot_date = today;
    snapshot.display_horizon_date = today + Days::new(DISPLAY.into());
    snapshot.calc_horizon_date = calculation_horizon(long, today, snapshot.display_horizon_date)?;
    let (forecasts, sales): (Vec<_>, Vec<_>) = long
        .demands
        .iter()
        .cloned()
        .partition(|d| matches!(d.demand, DemandRef::Forecast(_)));
    snapshot.demands = window::demands(
        &sales,
        &forecasts,
        &snapshot.policies,
        snapshot.calc_horizon_date,
    );
    Ok(snapshot)
}

// Removes the master data that an extraction on this day does not read.
fn trim(snapshot: &mut PlanningSnapshot) {
    let (start, end) = (snapshot.snapshot_date, snapshot.calc_horizon_date);
    let mut used = Vec::new();
    for source in &mut snapshot.sources {
        if source.effective_date.is_some_and(|date| date > end)
            || source.expiration_date.is_some_and(|date| date < start)
        {
            source.bom_revision_id = None;
            source.operation_yields.clear();
            source.operation_ids.clear();
            source.lead_time_fixed_days = None;
            source.lead_time_per_unit_days = None;
        }
        used.extend(source.bom_revision_id.clone());
    }
    snapshot.boms.retain(|bom| used.contains(&bom.id));
    if let Some(capacity) = &mut snapshot.capacity {
        capacity.routes.retain(|id, _| used.contains(id));
        let end = end + Days::new(1831);
        for center in capacity.work_centers.values_mut() {
            center.dates.retain(|date, _| (start..end).contains(date));
        }
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_long_read_moved_to_a_later_day_equals_an_extraction_on_that_day(
    pool: PgPool,
) -> TestResult {
    factory(&pool).await?;
    let mut db = pool.acquire().await?;
    for timezone in ["UTC", "America/New_York"] {
        sqlx::query("UPDATE system_setting SET timezone = $1")
            .bind(timezone)
            .execute(&pool)
            .await?;
        let mut opts = options(midnight(&mut db, day(0)).await?);
        opts.read_through = Some(day(330));
        let long = extract(&pool, &opts).await?.snapshot;
        assert_eq!(long.snapshot_date, day(0));
        assert_eq!(long.display_horizon_date, day(20));
        assert_eq!(long.calc_horizon_date, day(330));
        assert_eq!(long.boms.len(), 2);
        let mut makes = 0;
        let mut planned = 0;
        for today in [0, 1, 6, 40, 62, 63, 89, 101, 130, 170, 201, 270] {
            let today = day(today);
            let expected = extract(&pool, &options(midnight(&mut db, today).await?))
                .await?
                .snapshot;
            let moved = move_to(&long, today)?;
            // A replan can keep the unused master data. The plan is the same.
            let result = plan(&moved)?;
            assert_eq!(result, plan(&expected)?, "{timezone}, {today}");
            planned += result.planned_orders.len();
            let mut exact = moved;
            trim(&mut exact);
            assert_eq!(exact, expected, "{timezone}, {today}");
            makes += expected.boms.len();
        }
        assert!(
            makes > 12,
            "the second made item must enter during the year"
        );
        assert!(planned > 100, "the comparison needs planned orders");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_long_read_keeps_the_yield_and_the_combined_needs(pool: PgPool) -> TestResult {
    let f = factory(&pool).await?;
    sqlx::query("UPDATE bom_operation SET operation_yield_pct=80")
        .execute(&pool)
        .await?;
    // The system setting must not replace the days of the policy.
    sqlx::query("UPDATE system_setting SET combine_days = 2")
        .execute(&pool)
        .await?;
    let gear: Uuid = sqlx::query_scalar("SELECT id FROM item WHERE number = 'test-gear'")
        .fetch_one(&f.pool)
        .await?;
    let mut db = pool.acquire().await?;
    let mut horizons = Vec::new();
    for days in [0, 30] {
        let pooled = |snapshot_at| ExtractOptions {
            combine_days: Some(CombineDays::Days(days)),
            ..options(snapshot_at)
        };
        let mut opts = pooled(midnight(&mut db, day(0)).await?);
        opts.read_through = Some(day(330));
        let read = extract_on(&mut db, &opts).await?;
        assert_eq!(read.combine_days, Some(days));
        let long = read.snapshot;
        let makes: Vec<_> = long
            .sources
            .iter()
            .filter(|s| s.source_type == SourceType::Make)
            .collect();
        assert_eq!(makes.len(), 2);
        assert!(makes.iter().all(|s| s.item_yield() == Decimal::from(80)));
        // Only the gear is made at all times. Kits can also be bought.
        for policy in &long.policies {
            let only_made = policy.item_id == ExtKey(gear.to_string());
            assert_eq!(policy.combine_days == days, only_made, "{policy:?}");
        }
        for today in [0, 40, 89, 201] {
            let today = day(today);
            let expected = extract(&pool, &pooled(midnight(&mut db, today).await?))
                .await?
                .snapshot;
            let mut moved = move_to(&long, today)?;
            horizons.push(moved.calc_horizon_date);
            let result = plan(&moved)?;
            assert_eq!(result, plan(&expected)?, "{days}, {today}");
            assert!(
                result
                    .planned_orders
                    .iter()
                    .any(|order| order.start_qty > order.quantity)
            );
            trim(&mut moved);
            assert_eq!(moved, expected, "{days}, {today}");
        }
    }
    // Combined needs extend the horizon of the same planning day.
    assert!(horizons[4] > horizons[0], "{horizons:?}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_short_read_range_shows_the_range_that_the_last_day_needs(pool: PgPool) -> TestResult {
    factory(&pool).await?;
    // Bolts take longer than all other parts, but only the made kit needs them.
    sqlx::query(
        "UPDATE item_source s SET lead_time_days = 60
         FROM item i WHERE i.id = s.item_id AND i.number = 'test-bolt'",
    )
    .execute(&pool)
    .await?;
    let mut opts = options(at(0));
    let days = |last: i32| (0..=last).map(|n| (day(n), day(n) + Days::new(DISPLAY.into())));
    // The company starts to make the kit after this range.
    opts.read_through = Some(day(130));
    let short = extract(&pool, &opts).await?.snapshot;
    let needed = calculation_horizons(&short, days(200))?;
    let needed = needed.into_iter().max().ok_or("no day")?;
    assert!(needed > short.calc_horizon_date);
    opts.read_through = Some(needed);
    let long = extract(&pool, &opts).await?.snapshot;
    let horizons = calculation_horizons(&long, days(200))?;
    let last = horizons.iter().copied().max().ok_or("no day")?;
    // The BOM of the kit adds one more level, which only the second read contains.
    assert!(last > needed);
    opts.read_through = Some(last);
    let enough = extract(&pool, &opts).await?.snapshot;
    assert_eq!(calculation_horizons(&enough, days(200))?, horizons);
    assert_eq!(enough.calc_horizon_date, last);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_read_range_inside_the_normal_horizon_changes_nothing(pool: PgPool) -> TestResult {
    factory(&pool).await?;
    let mut opts = options(at(0));
    let normal = extract(&pool, &opts).await?;
    for date in [day(-5), day(3), normal.snapshot.calc_horizon_date] {
        opts.read_through = Some(date);
        assert_eq!(extract(&pool, &opts).await?, normal, "{date}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_sale_shipped_in_memory_uses_the_same_forecasts_as_in_the_database(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let mut sales = Vec::new();
    for (n, (back, fwd)) in [(0, 0), (3, 0), (0, 5), (6, 4), (30, 1)]
        .into_iter()
        .enumerate()
    {
        let item = f.item(&format!("item-{n}")).await?;
        let number = i32::try_from(n)?;
        f.buy(item, 2 + number).await?;
        sqlx::query(
            "UPDATE item_planning_policy SET forecast_consume_back_days = $2,
                 forecast_consume_fwd_days = $3 WHERE item_id = $1",
        )
        .bind(item)
        .bind(back)
        .bind(fwd)
        .execute(&pool)
        .await?;
        // Uneven steps leave sales with and without a bucket in reach.
        for k in 0..18 {
            f.forecast(item, "baseline", 4, k * (k + 5) / 3 - 10 + number)
                .await?;
        }
        let order = f.sales_order(&format!("sale-{n}")).await?;
        for k in 0..40 {
            let need = k * 3 - 12 + number;
            sales.push((f.sales_line(order, k + 1, item, 6, 0, need).await?, k));
        }
    }
    let mut opts = options(at(0));
    opts.read_through = Some(day(140));
    let mut long = extract(&pool, &opts).await?.snapshot;
    assert!(long.demands.iter().all(|d| d.fulfilled_qty.is_zero()));
    // Two of three lines ship, half of them only in part.
    for (line, k) in sales {
        let shipped = [0, 6, 2][usize::try_from(k % 3)?];
        sqlx::query(
            "UPDATE sales_order_line SET fulfilled_quantity = $2::int, status_id =
                 (SELECT id FROM sales_order_line_status
                  WHERE code = CASE WHEN $2::int = 6 THEN 'closed' ELSE 'open' END)
             WHERE id = $1",
        )
        .bind(line)
        .bind(shipped)
        .execute(&pool)
        .await?;
        let id = DemandRef::SalesOrderLine(ExtKey(line.to_string()));
        if let Some(row) = long.demands.iter_mut().find(|d| d.demand == id) {
            row.quantity -= Decimal::from(shipped);
            row.fulfilled_qty = shipped.into();
        }
    }
    let mut dropped = 0;
    for today in [0, 5, 12, 33, 60, 85] {
        let expected = extract(&pool, &options(at(today))).await?.snapshot;
        let moved = move_to(&long, day(today))?;
        assert_eq!(moved.demands, expected.demands, "day {today}");
        dropped += long.demands.len() - moved.demands.len();
    }
    assert!(dropped > 0);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_shipped_sale_without_a_date_leaves_the_list_of_sales(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let mut lines = Vec::new();
    // The first sale has a date. The others have none. The third has shipped
    // units at the start, and the last has a release for a part of its quantity.
    for (n, shipped) in [0, 0, 2, 0].into_iter().enumerate() {
        let item = f.item(&format!("item-{n}")).await?;
        f.buy(item, 2).await?;
        f.forecast(item, "baseline", 5, 2).await?;
        let order = f.sales_order(&format!("sale-{n}")).await?;
        lines.push(f.sales_line(order, 1, item, 5, shipped, 0).await?);
    }
    f.sales_release(lines[3], 1, 3, 1).await?;
    sqlx::query(
        "UPDATE item_planning_policy SET forecast_consume_back_days = 3,
             forecast_consume_fwd_days = 3",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "UPDATE sales_order_line SET promised_at = NULL, requested_at = NULL WHERE id <> $1",
    )
    .bind(lines[0])
    .execute(&pool)
    .await?;
    let mut opts = options(at(0));
    opts.read_through = Some(day(100));
    let mut long = extract(&pool, &opts).await?.snapshot;
    // The snapshot does not show which dates are missing.
    let undated: Vec<Uuid> = sqlx::query_scalar(
        "SELECT l.id FROM sales_order_line l
         JOIN sales_order h ON h.id = l.sales_order_id
         JOIN sales_order_status hs ON hs.id = h.status_id
         JOIN sales_order_line_status ls ON ls.id = l.status_id
         WHERE hs.open AND ls.open AND coalesce(l.promised_at, l.requested_at) IS NULL
         ORDER BY l.id",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(undated, lines[1..]);

    // All sales ship on the first day.
    sqlx::query(
        "UPDATE sales_order_line SET fulfilled_quantity = ordered_quantity,
             status_id = (SELECT id FROM sales_order_line_status WHERE code = 'closed')",
    )
    .execute(&pool)
    .await?;
    // Without a date, the shipped units of a closed line consume no forecast.
    long.demands.retain(|row| {
        !undated
            .iter()
            .any(|id| row.demand == DemandRef::SalesOrderLine(ExtKey(id.to_string())))
    });
    for row in &mut long.demands {
        if !matches!(row.demand, DemandRef::Forecast(_)) {
            row.fulfilled_qty += row.quantity;
            row.quantity = Decimal::ZERO;
        }
    }
    let expected = extract(&pool, &options(at(1))).await?.snapshot;
    let moved = move_to(&long, day(1))?;
    let result = plan(&moved)?;
    assert_eq!(result, plan(&expected)?);
    assert_eq!(moved.demands, expected.demands);
    // Only the dated sale and the release still consume their forecasts.
    let planned: Decimal = result.planned_orders.iter().map(|o| o.quantity).sum();
    assert_eq!(planned, Decimal::from(12));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn extraction_reads_the_open_transaction(pool: PgPool) -> TestResult {
    let f = factory(&pool).await?;
    let opts = options(at(0));
    let stored = extract(&pool, &opts).await?;
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    assert_eq!(extract_on(&mut tx, &opts).await?, stored);
    // A commit of another session stays invisible to a second policy.
    f.stock("late", f.item("late").await?, 3).await?;
    assert_eq!(extract_on(&mut tx, &opts).await?, stored);
    tx.commit().await?;
    assert_ne!(extract(&pool, &opts).await?, stored);

    // The caller also keeps control of its own changes.
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM demand_forecast")
        .execute(&mut *tx)
        .await?;
    let changed = extract_on(&mut tx, &opts).await?;
    let forecast = |d: &mrp_core::DemandOccurrence| matches!(d.demand, DemandRef::Forecast(_));
    assert!(!changed.snapshot.demands.iter().any(forecast));
    tx.rollback().await?;
    assert!(
        extract(&pool, &opts)
            .await?
            .snapshot
            .demands
            .iter()
            .any(forecast)
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn policy_settings_replace_the_system_settings_for_one_extraction(
    pool: PgPool,
) -> TestResult {
    let f = factory(&pool).await?;
    let hours = |snapshot: &PlanningSnapshot| -> TestResult<(CapacityDay, u32)> {
        let input = snapshot.capacity.as_ref().ok_or("capacity must be on")?;
        let center = &input.work_centers[&ExtKey(f.site.work_center.to_string())];
        Ok((center.weekly[0], input.capacity_buffer_days))
    };
    let day = |percent: i64| CapacityDay {
        station_s: 57_600,
        bucket_s: 576 * percent,
    };
    let system = options(at(0));
    let mut policy = system.clone();
    policy.capacity_limit_pct = Some(Decimal::new(600, 1));
    policy.capacity_buffer_days = Some(4);
    assert_eq!(
        hours(&extract(&pool, &system).await?.snapshot)?,
        (day(90), 0)
    );
    let changed = extract(&pool, &policy).await?.snapshot;
    assert_eq!(hours(&changed)?, (day(60), 4));
    // Zero days replace a stored buffer. A missing value uses it.
    sqlx::query("UPDATE system_setting SET capacity_buffer_days = 7, capacity_limit_pct = 50")
        .execute(&pool)
        .await?;
    policy.capacity_buffer_days = Some(0);
    assert_eq!(
        hours(&extract(&pool, &policy).await?.snapshot)?,
        (day(60), 0)
    );
    assert_eq!(
        hours(&extract(&pool, &system).await?.snapshot)?,
        (day(50), 7)
    );

    let run = RunOptions {
        run_type: RunType::Simulation,
        extract: policy.clone(),
        snapshot_uri: None,
    };
    let outcome = wamn_mrp::run(&pool, &run).await?;
    assert_eq!(outcome.capacity_limit_pct.as_deref(), Some("60"));
    assert_eq!(outcome.capacity_buffer_days, Some(0));

    // The limit of the work center wins over both.
    sqlx::query("UPDATE work_center SET capacity_limit_pct = 25")
        .execute(&pool)
        .await?;
    assert_eq!(
        hours(&extract(&pool, &policy).await?.snapshot)?,
        (day(25), 0)
    );

    // Without capacity planning the two settings have no effect.
    policy.plan_capacity = Some(false);
    assert_eq!(extract(&pool, &policy).await?.snapshot.capacity, None);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_policy_limit_outside_1_to_100_percent_is_an_error(pool: PgPool) -> TestResult {
    for limit in [Decimal::ZERO, Decimal::new(99, 2), Decimal::new(10_001, 2)] {
        let mut opts = options(at(0));
        opts.capacity_limit_pct = Some(limit);
        let error = extract(&pool, &opts)
            .await
            .err()
            .ok_or("expected an error")?;
        assert!(error.is_invalid_option());
        assert!(error.to_string().contains("capacity_limit_pct"));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_long_range_with_two_revisions_leaves_the_source_without_a_revision(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let gear = f.item("gear").await?;
    let bom = f.bom("gear", gear).await?;
    let source = f.make(gear, bom, 3).await?;
    sqlx::query("UPDATE item_source SET bom_revision_id = NULL WHERE id = $1")
        .bind(source)
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO bom_revision (bom_id, site_location_id, revision, number, status_id, effective_at)
         SELECT bom_id, site_location_id, 'B', number || '-B', status_id, $2
         FROM bom_revision WHERE id = $1",
    )
    .bind(bom.revision)
    .bind(at(100))
    .execute(&pool)
    .await?;
    let mut opts = options(at(0));
    let revision = |s: &PlanningSnapshot| {
        let row = s.sources.iter().find(|s| s.source_type == SourceType::Make);
        row.and_then(|s| s.bom_revision_id.clone())
    };
    let normal = extract(&pool, &opts).await?.snapshot;
    assert_eq!(revision(&normal), Some(ExtKey(bom.revision.to_string())));
    opts.read_through = Some(day(99));
    assert_eq!(
        revision(&extract(&pool, &opts).await?.snapshot),
        revision(&normal)
    );
    // The first plan would work. The simulation must refuse this range before it starts.
    opts.read_through = Some(day(100));
    assert_eq!(revision(&extract(&pool, &opts).await?.snapshot), None);
    Ok(())
}

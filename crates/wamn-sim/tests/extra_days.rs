//! Extra days of complete simulations on a small database.

#[path = "common/factory.rs"]
mod factory;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::NaiveDate;
use factory::{Factory, TestResult, decimal, prepare, settings};
use mrp_core::fixture::day;
use mrp_core::horizon::calculation_horizons;
use sim_core::result::TrialValues;
use sim_core::runner::{NoRunWatch, run};
use sim_core::settings::{ByGroup, Change, EventVariants, LateVariant, Policy, Range, RunSettings};
use sqlx::PgPool;
use tokio::time::sleep;
use uuid::Uuid;
use wamn_sim::{
    Error, RunStatus, StoredRun, cancel_run, format_run, read_record, read_run, start_data,
    start_run,
};

const DISPLAY_DAYS: i32 = factory::DISPLAY.cast_signed();

/// Fifteen days with the default of 180 extra days. Later sales follow until day 27.
fn short() -> RunSettings {
    let mut settings = settings(12, &["base", "every fifth day"]);
    settings.warm_up_days = 3;
    settings.max_extra_days = 180;
    settings.policies[1].replan_days = 5;
    settings
}

async fn simulate(pool: &PgPool, run: RunSettings) -> Result<StoredRun, Error> {
    let run = start_run(pool, run.into()).await?;
    let id = run.run_id();
    run.complete(|_| {}).await?;
    read_run(pool, id).await
}

async fn item_costs(pool: &PgPool, run: Uuid) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT (to_jsonb(c) - 'sim_run_id')::text FROM sim_item_cost c WHERE sim_run_id = $1
         ORDER BY policy_number, item_id, site_location_id",
    )
    .bind(run)
    .fetch_all(pool)
    .await
}

fn trials(run: &StoredRun) -> Vec<TrialValues> {
    let cases = run.results.iter().flatten();
    cases.flat_map(|case| case.trials().to_vec()).collect()
}

/// Every value that must not see the extra days.
fn counted(run: &StoredRun) -> Vec<TrialValues> {
    let rows = trials(run).into_iter();
    rows.map(|trial| TrialValues {
        lines_on_time: 0,
        lines_late: 0,
        lines_not_shipped: 0,
        average_days_late: None,
        max_days_late: None,
        average_age_not_shipped: None,
        extra_days: None,
        ..trial
    })
    .collect()
}

/// Returns the warnings of a run without the one about its short warm-up.
fn warnings(run: &StoredRun) -> Vec<&str> {
    let warnings = run.record.warnings.iter().flatten().map(String::as_str);
    let (short, others): (Vec<_>, _) = warnings.partition(|text| text.starts_with("The warm-up "));
    assert_eq!(short.len(), 1, "{:?}", run.record.warnings);
    others
}

#[sqlx::test(migrations = "../../migrations")]
async fn extra_days_change_only_the_shipments_and_are_stored(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "America/New_York").await?;
    f.demand().await?;
    sqlx::query("UPDATE system_setting SET plan_capacity = true")
        .execute(&pool)
        .await?;
    let mut settings = short();
    settings.trials = 2;
    let range = |low, high| Range::normal(decimal(low), decimal(high));
    settings.event_variants = EventVariants {
        run_time_pct: vec![range("-10", "100")],
        late_purchases: vec![LateVariant {
            percent: 40.into(),
            days: range("1", "15"),
        }],
        ..EventVariants::default()
    };
    settings.max_extra_days = 0;
    let without = simulate(&pool, settings.clone()).await?;
    settings.max_extra_days = 40;
    let with = simulate(&pool, settings).await?;

    assert_eq!(counted(&with), counted(&without));
    let [with_costs, without_costs] = [
        item_costs(&pool, with.record.id).await?,
        item_costs(&pool, without.record.id).await?,
    ];
    assert!(!with_costs.is_empty());
    assert_eq!(with_costs, without_costs);
    // The gasket of the cap never comes, so each trial uses all extra days.
    for (before, after) in trials(&without).iter().zip(trials(&with)) {
        assert_eq!((before.extra_days, after.extra_days), (Some(0), Some(40)));
        assert!(after.lines_not_shipped >= 1);
    }
    assert!(warnings(&without).is_empty());
    let warnings = warnings(&with);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    for (warning, policy) in warnings.iter().zip(["base", "every fifth day"]) {
        assert!(
            warning.starts_with(&format!("Policy {policy}: ")),
            "{warning}"
        );
        assert!(
            warning.contains(" after 40 extra days in the worst trial. 2 of 2 "),
            "{warning}"
        );
    }
    // Both policies make a schedule on each of 55 days, in two trials.
    let record = &with.record;
    assert_eq!((record.replans_done, record.replans_total), (220, 220));
    let text = format_run(&with);
    assert!(text.contains("Extra days after the counted days"), "{text}");

    // A run from before the extra days has no number.
    sqlx::raw_sql(
        "ALTER TABLE sim_result DISABLE TRIGGER sim_result_write_guard;
         UPDATE sim_result SET extra_days = NULL",
    )
    .execute(&pool)
    .await?;
    let old = read_run(&pool, with.record.id).await?;
    assert!(trials(&old).iter().all(|trial| trial.extra_days.is_none()));
    assert!(!format_run(&old).contains("Extra days after"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_ends_with_its_last_line_and_counts_all_plans(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    // The cap waits for a part that nobody orders. The slow part comes after 60 days.
    sqlx::query("DELETE FROM sales_order_line WHERE item_id = $1")
        .bind(f.cap)
        .execute(&pool)
        .await?;
    let mut settings = short();
    settings.days = 20;
    let run = simulate(&pool, settings).await?;
    for trial in trials(&run) {
        assert_eq!(trial.lines_not_shipped, 0, "{trial:?}");
        let extra = trial.extra_days.ok_or("no extra days")?;
        assert!((38..120).contains(&extra), "{extra}");
        // The valve is due on day 20, and the extra days start on day 23.
        assert_eq!(trial.max_days_late, Some(extra + 2));
    }
    let record = &run.record;
    assert_eq!(record.replans_done, record.replans_total);
    // Both policies can make a schedule on each of 203 days.
    assert_eq!(record.replans_total, 2 * 203);
    assert!(warnings(&run).is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn wrong_data_of_the_extra_days_shortens_them(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let without = simulate(
        &pool,
        RunSettings {
            max_extra_days: 0,
            ..short()
        },
    )
    .await?;
    // The plan of day 47 has no source for the wire.
    sqlx::query("UPDATE item_source SET expiration_at = '2026-02-20T00:00Z' WHERE item_id = $1")
        .bind(f.wire)
        .execute(&pool)
        .await?;
    let run = simulate(&pool, short()).await?;
    assert_eq!(counted(&run), counted(&without));
    let extra: Vec<_> = trials(&run).iter().map(|trial| trial.extra_days).collect();
    assert_eq!(extra, [Some(32); 2]);
    let record = &run.record;
    assert_eq!(record.replans_done, record.replans_total);
    assert_eq!(record.settings["max_extra_days"], 180);
    let warnings = record.warnings.as_ref().ok_or("no warnings")?;
    let expected = "The run has at most 32 extra days after the counted days. \
                    1 item has no valid source for a plan of the run: test-wire at test-east \
                    (plan of 2026-02-21, last source ends on 2026-02-20).";
    assert_eq!(warnings[0], expected);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_new_revision_after_the_counted_days_leaves_no_extra_days(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut settings = short();
    settings.max_extra_days = 0;
    let without = simulate(&pool, settings).await?;
    // The horizon of the last counted plan ends before this date.
    let start: NaiveDate = day(200);
    sqlx::query("UPDATE item_source SET bom_revision_id = NULL WHERE item_id = $1")
        .bind(f.pump)
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO bom_revision (bom_id, site_location_id, revision, number, status_id, effective_at)
         SELECT r.bom_id, r.site_location_id, 'B', 'pump-B', r.status_id, $2::date
         FROM bom_revision r JOIN item_source s ON s.bom_id = r.bom_id WHERE s.item_id = $1",
    )
    .bind(f.pump)
    .bind(start)
    .execute(&pool)
    .await?;
    let run = simulate(&pool, short()).await?;
    assert_eq!(trials(&run), trials(&without));
    let record = &run.record;
    assert_eq!(record.replans_done, record.replans_total);
    let warnings = record.warnings.as_ref().ok_or("no warnings")?;
    let expected = "The run has no extra days after the counted days. ";
    assert!(warnings[0].starts_with(expected), "{warnings:?}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_a_used_extra_day_calculates_its_horizon(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let complete = prepare(&pool, short()).await?;
    let mut data = start_data(&pool, &complete).await?;
    // 15 counted plans, and the first and the last plan of the extra days.
    let inputs = &data.bases[0];
    assert_eq!(data.cases[0].horizons.len(), 17);
    let later = run(&data, &NoRunWatch)?;

    let days = (0..195).map(|n| (day(n), day(n + DISPLAY_DAYS)));
    let horizons = calculation_horizons(&inputs.snapshot, days.clone())?;
    assert!(horizons.is_sorted());
    assert!(horizons.last() <= Some(&inputs.snapshot.calc_horizon_date));
    let mut full = (**inputs).clone();
    full.later_horizons = false;
    let horizons: BTreeMap<_, _> = days.clone().map(|(day, _)| day).zip(horizons).collect();
    let horizons = Arc::new(horizons);
    data.bases[0] = Arc::new(full);
    for case in &mut data.cases {
        assert_eq!(case.base, 0);
        case.horizons = horizons.clone();
    }
    assert_eq!(run(&data, &NoRunWatch)?, later);

    // A source that ends in the extra days adds its last day and the day after it. An end
    // after the last plan changes nothing.
    f.west.buy(f.shell, 9).await?;
    for (end, calculated) in [("2099-12-31", 17), ("2026-03-20", 19)] {
        sqlx::query(
            "UPDATE item_source SET expiration_at = $2::text::timestamptz
             WHERE item_id = $1 AND lead_time_days = 9",
        )
        .bind(f.shell)
        .bind(end)
        .execute(&pool)
        .await?;
        let data = start_data(&pool, &complete).await?;
        let inputs = &data.bases[0];
        assert_eq!(data.cases[0].horizons.len(), calculated, "{end}");
        let horizons = calculation_horizons(&inputs.snapshot, days.clone())?;
        assert!(horizons.iter().max() <= Some(&inputs.snapshot.calc_horizon_date));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_without_later_sales_has_a_warning(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut settings = short();
    settings.days = 30;
    settings.max_extra_days = 5;
    let run = simulate(&pool, settings).await?;
    let warnings = run.record.warnings.ok_or("no warnings")?;
    let expected = "No sale and no forecast is due from 2026-02-07 through ";
    assert!(warnings[0].starts_with(expected), "{warnings:?}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_cancel_works_in_the_extra_days(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut settings = short();
    settings.max_extra_days = 366;
    settings.trials = 50;
    settings.threads = Some(1);
    settings.policies.truncate(1);
    let counted_plans = 15;
    let run = start_run(&pool, settings.into()).await?;
    let id = run.run_id();
    let work = tokio::spawn(run.complete(|_| {}));
    let stopped = loop {
        let record = read_record(&pool, id).await?;
        assert_eq!(record.status, RunStatus::Running);
        // Each trial has 381 plans. This one works in its extra days.
        if record.replans_done % 381 > counted_plans {
            break record;
        }
        sleep(Duration::from_millis(100)).await;
    };
    assert!(stopped.replans_done < stopped.replans_total);
    cancel_run(&pool, id).await?;
    let error = work.await?.err().ok_or("the run was not canceled")?;
    assert!(error.is_run_canceled(), "{error}");
    let record = read_record(&pool, id).await?;
    assert_eq!(record.status, RunStatus::Canceled);
    assert!(record.replans_done < record.replans_total);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_closure_after_the_counted_days_ends_only_the_extra_days(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    // The calendars of the run end before the stations open again.
    sqlx::query(
        "INSERT INTO shift_calendar_exception (id, shift_calendar_id, start_at, end_at, available)
         SELECT uuidv7(), id, '2026-02-10T00:00Z', '2036-01-13T00:00Z', false FROM shift_calendar",
    )
    .execute(&pool)
    .await?;
    let mut settings = short();
    settings.max_extra_days = 0;
    let without = simulate(&pool, settings).await?;
    let run = simulate(&pool, short()).await?;
    assert_eq!(counted(&run), counted(&without));
    // The stations close on day 36. The second policy has its next plan on day 40, but
    // it makes a schedule on each day.
    let extra: Vec<_> = trials(&run).iter().map(|trial| trial.extra_days).collect();
    assert_eq!(extra, [Some(21), Some(21)]);
    let record = &run.record;
    assert_eq!(record.replans_done, record.replans_total);
    let warnings = warnings(&run);
    assert_eq!(warnings.len(), 4, "{warnings:?}");
    for (warning, start) in warnings.iter().zip([
        "Policy base: the extra days end before 2026-02-10, because the plan does not fit the ",
        "Policy every fifth day: the extra days end before 2026-02-10, because the plan does not ",
    ]) {
        assert!(warning.starts_with(start), "{warnings:?}");
        assert!(
            warning.contains("no shift of its stations is long enough"),
            "{warnings:?}"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_database_error_keeps_its_reason(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    let complete = prepare(&pool, short()).await?;
    sqlx::query("ALTER TABLE sched_site_policy RENAME TO other")
        .execute(&pool)
        .await?;
    let error = start_data(&pool, &complete).await.err().ok_or("no error")?;
    let text = error.to_string();
    assert!(
        text.contains("\"sched_site_policy\" does not exist"),
        "{text}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn impossible_plans_count_at_the_end_of_each_trial(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    // Only two extra days are possible, so 178 of 195 plans of a trial never happen.
    sqlx::query("UPDATE item_source SET expiration_at = '2026-01-21T00:00Z' WHERE item_id = $1")
        .bind(f.wire)
        .execute(&pool)
        .await?;
    let mut settings = short();
    settings.trials = 20;
    settings.threads = Some(1);
    settings.policies.truncate(1);
    let run = start_run(&pool, settings.into()).await?;
    let id = run.run_id();
    let work = tokio::spawn(run.complete(|_| {}));
    let mut seen = false;
    loop {
        let record = read_record(&pool, id).await?;
        // The second trial can end between the reads of the two counters.
        assert!(
            record.replans_done <= (record.trials_done + 2) * 195,
            "{record:?}"
        );
        seen |= record.warnings.is_some() && record.status == RunStatus::Running;
        if record.status != RunStatus::Running {
            assert_eq!(record.replans_done, record.replans_total);
            break;
        }
        sleep(Duration::from_millis(50)).await;
    }
    work.await??;
    assert!(seen, "the run ended before the first look");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_in_progress_knows_its_open_plans(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut settings = short();
    // The run is long enough for a heartbeat, and a cancel ends it.
    settings.trials = 1_000;
    settings.threads = Some(1);
    let run = start_run(&pool, settings.into()).await?;
    let id = run.run_id();
    let work = tokio::spawn(run.complete(|_| {}));
    let (record, open) = loop {
        let record = read_record(&pool, id).await?;
        assert_eq!(record.status, RunStatus::Running);
        if let Some(open) = record.open_replans {
            break (record, open);
        }
        sleep(Duration::from_millis(50)).await;
    };
    assert!(
        open >= record.trials_total - record.trials_done,
        "{record:?}"
    );
    // The second policy needs much fewer plans than the extra days allow.
    assert!(
        open < record.replans_total - record.replans_done,
        "{record:?}"
    );
    cancel_run(&pool, id).await?;
    let error = work.await?.err().ok_or("canceled")?;
    assert!(error.is_run_canceled(), "{error}");
    assert_eq!(read_record(&pool, id).await?.open_replans, None);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_changed_case_keeps_its_counted_days_if_mrp_refuses_an_extra_day(
    pool: PgPool,
) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    // Nobody can make the cap, so each trial uses all possible extra days.
    sqlx::query(
        "UPDATE item_planning_policy SET lot_sizing_rule = 'foq', fixed_order_qty = 100
         WHERE item_id = $1",
    )
    .bind(f.wire)
    .execute(&pool)
    .await?;
    let mut settings = short();
    settings.policies.truncate(1);
    let mut changed = Policy {
        name: "small lots".into(),
        ..settings.policies[0].clone()
    };
    changed.item_settings.safety_stock_days = Some(ByGroup::All(Change::Set(3)));
    changed.item_settings.order_early_days = Some(ByGroup::All(Change::Set(2)));
    changed.item_settings.fixed_order_qty = Some(ByGroup::All(Change::Set(1.into())));
    settings.policies.push(changed);
    settings.max_extra_days = 40;
    // Only the plans of the extra days see this sale. It needs 300,000 lots of one wire.
    let data = start_data(&pool, &prepare(&pool, settings.clone()).await?).await?;
    let seen = data.cases[1].horizons[&day(14)];
    let need = i32::try_from((seen - day(0)).num_days())? + 5;
    let sale = f.east.sales_order("wires").await?;
    f.east.sales_line(sale, 1, f.wire, 300_000, 0, need).await?;

    settings.max_extra_days = 0;
    let without = simulate(&pool, settings.clone()).await?;
    settings.max_extra_days = 40;
    let with = simulate(&pool, settings).await?;
    assert_eq!(with.record.failed_cases, 0);
    assert_eq!(counted(&with), counted(&without));
    let extra: Vec<_> = trials(&with).iter().map(|trial| trial.extra_days).collect();
    assert_eq!(extra[0], Some(40));
    assert!(extra[1] < Some(40), "{extra:?}");
    let text = "Policy small lots: the extra days end before ";
    let warnings = warnings(&with);
    assert!(
        warnings.iter().any(|row| row.starts_with(text)),
        "{warnings:?}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_warning_names_only_the_days_that_were_read(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    // The last plan of the short run does not see these sales.
    sqlx::query(
        "UPDATE sales_order_line SET promised_at = '2026-06-20', requested_at = '2026-06-20'
         WHERE coalesce(promised_at, requested_at) >= '2026-01-20'",
    )
    .execute(&pool)
    .await?;
    let mut settings = short();
    settings.max_extra_days = 5;
    let data = start_data(&pool, &prepare(&pool, settings.clone()).await?).await?;
    let through = data.bases[0].snapshot.calc_horizon_date;
    let expected = format!("No sale and no forecast is due from 2026-01-20 through {through}. ");
    assert!(
        data.warnings[0].starts_with(&expected),
        "{:?}",
        data.warnings
    );

    let quiet = |data: &sim_core::input::StartData| {
        !data.warnings.iter().any(|text| text.starts_with("No sale"))
    };
    settings.max_extra_days = 180;
    let data = start_data(&pool, &prepare(&pool, settings.clone()).await?).await?;
    assert!(quiet(&data), "{:?}", data.warnings);
    // Without extra days or without a counted sale nobody waits for new work.
    settings.max_extra_days = 0;
    let data = start_data(&pool, &prepare(&pool, settings.clone()).await?).await?;
    assert!(quiet(&data), "{:?}", data.warnings);
    settings.max_extra_days = 5;
    sqlx::raw_sql("DELETE FROM sales_order_line_release; DELETE FROM sales_order_line")
        .execute(&pool)
        .await?;
    let data = start_data(&pool, &prepare(&pool, settings).await?).await?;
    assert!(quiet(&data), "{:?}", data.warnings);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_earliest_refused_plan_ends_the_extra_days_of_all_policies(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    // The daily policy has no source on day 47, the other one on day 50.
    sqlx::query("UPDATE item_source SET expiration_at = '2026-02-20T00:00Z' WHERE item_id = $1")
        .bind(f.wire)
        .execute(&pool)
        .await?;
    let mut settings = short();
    // Other planning settings, so each policy has its own extraction.
    settings.policies[1].display_horizon_days += 1;
    for _ in 0..2 {
        let data = start_data(&pool, &prepare(&pool, settings.clone()).await?).await?;
        assert_eq!(data.settings.max_extra_days, 32);
        settings.policies.reverse();
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_wrong_source_that_starts_later_ends_the_extra_days(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut settings = short();
    settings.policies.truncate(1);
    // This make source has no valid BOM revision. The costs do not see it, because they
    // belong to the counted days.
    let bom = f.west.bom("later", f.pump).await?;
    let source = f.west.make(f.pump, bom, 3).await?;
    let start = day(150);
    sqlx::query("UPDATE bom_revision SET effective_at = '2090-01-01' WHERE id = $1")
        .bind(bom.revision)
        .execute(&pool)
        .await?;
    sqlx::query(
        "UPDATE item_source SET effective_at = $2::date, bom_revision_id = NULL WHERE id = $1",
    )
    .bind(source)
    .bind(start)
    .execute(&pool)
    .await?;
    let data = start_data(&pool, &prepare(&pool, settings).await?).await?;
    let days = (0..195).map(|n| (day(n), day(n + DISPLAY_DAYS)));
    let horizons = calculation_horizons(&data.bases[0].snapshot, days)?;
    let possible = horizons.iter().take_while(|end| **end < start).count();
    assert!((20..180).contains(&possible), "{possible}");
    assert_eq!(
        usize::try_from(data.settings.max_extra_days)?,
        possible - 15
    );
    let expected = format!("The run has at most {} extra days ", possible - 15);
    assert!(
        data.warnings[0].starts_with(&expected),
        "{:?}",
        data.warnings
    );
    Ok(())
}

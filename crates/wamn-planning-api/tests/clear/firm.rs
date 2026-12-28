//! Firm orders and schedules that a clear meets.

use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::time::{sleep, timeout};

use super::{CLEAR, CONVERT, FIRM, IMPORT, MRP, SCHEDULE, SNAPSHOT, demo, plan, post, small_demo};

/// Plans with the hours of the work centers and returns the ID and the number of new orders.
async fn planned(pool: &PgPool) -> Result<(Value, i64)> {
    let run = json!({"snapshot_at": SNAPSHOT, "plan_capacity": true});
    let run = post(pool, MRP, run, 200).await?;
    let orders = run["counts"]["planned_orders"].as_i64().context("orders")?;
    Ok((run["run_id"].clone(), orders))
}

// A must finding of the review. MRP read the first need only from the deleted run.
#[sqlx::test(migrations = "../../migrations")]
async fn firm_orders_that_stay_are_not_planned_again(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    let demo = small_demo()?;
    let (mut orders, mut lines) = (Vec::new(), Vec::new());
    for day in 9..13 {
        let mut order = demo["sales_order"][0].clone();
        let mut line = demo["sales_order_line"][0].clone();
        let at = json!(format!("2026-01-{day:02}T00:00:00Z"));
        order["number"] = json!(format!("MORE-{day}"));
        line["sales_order"] = order["number"].clone();
        line["number"] = json!(format!("MORE-{day}-1"));
        line["ordered_quantity"] = json!("1");
        (line["requested_at"], line["promised_at"]) = (at.clone(), at);
        orders.push(order);
        lines.push(line);
    }
    let shifts = ["ASSY", "MACH"].map(|center| {
        json!({"work_center": {"site_location": "PLANT", "number": center}, "shift_calendar": "DAY"})
    });
    let more = json!({"sales_order": orders, "sales_order_line": lines,
                      "work_center_shift_calendar": shifts});
    post(&pool, IMPORT, more, 200).await?;
    // Each unit needs four hours, and the shop is open only on Mondays. So the lots are late.
    sqlx::raw_sql(
        "DELETE FROM sched_bom_operation_policy; UPDATE bom_operation SET run_rate = 0.25",
    )
    .execute(&pool)
    .await?;
    let (run, first) = planned(&pool).await?;
    assert!(first > 0);
    post(&pool, FIRM, json!({"run": run, "filters": {}}), 200).await?;
    let forecast = json!({"clear": "orders", "types": ["forecast"], "confirm": true});
    post(&pool, CLEAR, forecast.clone(), 200).await?;
    assert_eq!(planned(&pool).await?.1, 0);
    let saved: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mrp_firm_planned_order WHERE first_need_date IS NOT NULL",
    )
    .fetch_one(&pool)
    .await?;
    assert!(saved > 0);
    sqlx::raw_sql("CREATE TABLE saved_dates AS SELECT id,mrp_start_date,mrp_due_date FROM mrp_firm_planned_order;
        UPDATE mrp_firm_planned_order SET mrp_start_date=NULL, mrp_due_date=NULL")
        .execute(&pool).await?;
    let fallback =
        wamn_mrp::extract(&pool, &wamn_mrp::ExtractOptions::new(SNAPSHOT.parse()?)).await?;
    let dates: Vec<(uuid::Uuid, chrono::NaiveDate, chrono::NaiveDate)> =
        sqlx::query_as("SELECT id, release_date, available_date FROM mrp_firm_planned_order")
            .fetch_all(&pool)
            .await?;
    for (id, start, due) in dates {
        let supply = fallback
            .snapshot
            .supplies
            .iter()
            .find(|s| s.id.0 == id.to_string())
            .context("firm supply")?;
        assert_eq!(
            supply.mrp_dates.map(|d| (d.start, d.due)),
            Some((start, due))
        );
    }
    assert_eq!(planned(&pool).await?.1, 0);
    let late: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mrp_action_message
        WHERE mrp_run_id=(SELECT authoritative_run_id FROM mrp_planning_control)
        AND action_type='reschedule_in' AND suggested_date < scheduled_date",
    )
    .fetch_one(&pool)
    .await?;
    assert!(late > 0);
    sqlx::query("UPDATE mrp_firm_planned_order f SET mrp_start_date=d.mrp_start_date, mrp_due_date=d.mrp_due_date FROM saved_dates d WHERE d.id=f.id")
        .execute(&pool).await?;
    // The dates also stay after another clear and after the conversion.
    post(&pool, CLEAR, forecast, 200).await?;
    let converted = post(&pool, CONVERT, json!({"filters": {}}), 200).await?;
    assert_eq!(converted["failed"], 0);
    assert_eq!(planned(&pool).await?.1, 0);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_clear_waits_for_the_save_of_a_schedule_simulation(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    plan(&pool).await?;
    sqlx::raw_sql(
        "CREATE FUNCTION slow_save() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_sleep(2); RETURN NULL; END $$;
         CREATE TRIGGER slow_save AFTER INSERT ON sched_order
         FOR EACH STATEMENT EXECUTE FUNCTION slow_save()",
    )
    .execute(&pool)
    .await?;
    let run = json!({"snapshot_at": SNAPSHOT, "simulation": true});
    let save = post(&pool, SCHEDULE, run, 200);
    let clear = async {
        let saves = "SELECT EXISTS (SELECT FROM pg_stat_activity
                     WHERE datname = current_database() AND wait_event = 'PgSleep')";
        timeout(Duration::from_secs(30), async {
            while !sqlx::query_scalar::<_, bool>(saves)
                .fetch_one(&pool)
                .await?
            {
                sleep(Duration::from_millis(20)).await;
            }
            anyhow::Ok(())
        })
        .await??;
        let clear = json!({"clear": "everything", "stop_runs": true, "confirm": true});
        post(&pool, CLEAR, clear, 200).await
    };
    let (save, clear) = tokio::join!(save, clear);
    save?;
    assert_eq!(clear?["goes"]["schedules"], 1);
    Ok(())
}

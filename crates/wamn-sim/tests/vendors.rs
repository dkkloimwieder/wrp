//! Vendors of a stored run: their data, the choice between them and their results.

#[path = "common/factory.rs"]
mod factory;

use factory::{Factory, TestResult, decimal, prepare, settings};
use mrp_core::ExtKey;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sim_core::settings::{EventVariants, OutageVariant, Range, RunSettings, VendorChoice};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::metric::{MetricRequest, list_metrics, read_metrics};
use wamn_sim::{check_settings, complete_settings, parse_settings, start_data, start_run};

fn key(id: Uuid) -> ExtKey {
    ExtKey(id.to_string())
}

/// Adds a cheaper vendor with a second source of the shells and returns the vendor.
async fn second_vendor(pool: &PgPool, f: &Factory) -> TestResult<Uuid> {
    let vendor = f.west.vendor("cheap", None).await?;
    sqlx::query(
        "INSERT INTO item_source (id, item_id, site_location_id, source_type, vendor_id,
                                  lead_time_days, priority, unit_cost, on_time_pct,
                                  days_late_low, days_late_likely, days_late_high)
         SELECT uuidv7(), item_id, site_location_id, 'buy', $2, lead_time_days, 2, 3.5, 70, 3, 7, 25
         FROM item_source WHERE item_id = $1",
    )
    .bind(f.shell)
    .bind(vendor)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO vendor_performance SELECT DISTINCT vendor_id, 90, 1, 3, 10 FROM item_source
         WHERE source_type = 'buy' AND vendor_id <> $1",
    )
    .bind(vendor)
    .execute(pool)
    .await?;
    Ok(vendor)
}

fn two_choices() -> RunSettings {
    let mut settings = settings(27, &["stored", "cheapest"]);
    settings.policies[1].vendor_choice = VendorChoice::Cheapest;
    settings.trials = 2;
    settings.seed = 3;
    settings
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_start_reads_the_prices_and_the_reliability(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let cheap = second_vendor(&pool, &f).await?;
    let mut settings = two_choices();
    settings.policies[1].vendor_choice = VendorChoice::MostReliable;
    let complete = prepare(&pool, settings).await?;
    let data = start_data(&pool, &complete).await?;
    let sources = &data.bases[0].snapshot.sources;
    let of = |vendor: Uuid| {
        let mut rows = sources.iter();
        let row =
            rows.find(|row| row.item_id == key(f.shell) && row.vendor_id == Some(key(vendor)));
        row.ok_or("no source")
    };
    let normal: Uuid = sqlx::query_scalar("SELECT vendor_id FROM vendor_performance")
        .fetch_one(&pool)
        .await?;
    let (first, second) = (of(normal)?, of(cheap)?);
    let vendors = &data.vendors;
    assert_eq!(vendors.numbers[&key(cheap)], "test-cheap");
    assert_eq!(vendors.prices[&first.id], Decimal::from(4));
    assert_eq!(vendors.prices[&second.id], decimal("3.5"));
    let late = |id, vendor| {
        let found = vendors.reliability(Some(id), Some(&key(vendor)));
        found.map(|row| (row.on_time_pct, row.days_late_likely))
    };
    assert_eq!(late(&first.id, normal), Some((90.into(), 3.into())));
    assert_eq!(late(&second.id, cheap), Some((70.into(), 7.into())));
    // The open purchase of the shells came from the first vendor.
    let open = &data.bases[0].opening.purchases;
    assert_eq!(open[0].item_source_id.as_ref(), Some(&first.id));
    // Both policies have the same data, but the second one has another order of the sources.
    let start = |case: usize| data.inputs(&data.cases[case]);
    let priorities = |case: usize| -> TestResult<Vec<u32>> {
        let inputs = start(case)?;
        let rows = inputs.snapshot.sources.iter();
        let rows = rows.filter(|row| row.item_id == key(f.shell));
        Ok(rows.map(|row| row.priority).collect())
    };
    assert_eq!(
        priorities(0)?,
        priorities(1)?,
        "the first vendor is more reliable"
    );

    sqlx::query("DELETE FROM vendor_performance")
        .execute(&pool)
        .await?;
    sqlx::query(
        "UPDATE item_source SET on_time_pct = NULL, days_late_low = NULL,
                                days_late_likely = NULL, days_late_high = NULL",
    )
    .execute(&pool)
    .await?;
    let data = start_data(&pool, &complete).await?;
    let text = "No vendor has values for its reliability, so Most reliable keeps the stored order.";
    assert!(
        data.warnings.iter().any(|row| row == text),
        "{:?}",
        data.warnings
    );
    Ok(())
}

async fn values(pool: &PgPool, run: Uuid, metrics: &str) -> TestResult<Value> {
    let words = |text: &str| text.split(',').map(str::to_owned).collect();
    let request = MetricRequest {
        metrics: words(metrics),
        by: words("policy,vendor"),
        limit: 100,
        ..MetricRequest::default()
    };
    Ok(json!(read_metrics(pool, run, &request).await?))
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_has_one_row_for_each_vendor(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let cheap = second_vendor(&pool, &f).await?;
    let mut settings = two_choices();
    settings.event_variants = EventVariants {
        vendor_performance: vec![true],
        vendor_outages: vec![OutageVariant {
            mean_days_between: 20.into(),
            days: Range::normal(2.into(), 5.into()),
        }],
        ..EventVariants::default()
    };
    let before: Vec<String> = sqlx::query_scalar("SELECT s::text FROM item_source s ORDER BY 1")
        .fetch_all(&pool)
        .await?;
    let run = start_run(&pool, settings.into()).await?;
    let id = run.run_id();
    run.complete(|_| {}).await?;
    let after: Vec<String> = sqlx::query_scalar("SELECT s::text FROM item_source s ORDER BY 1")
        .fetch_all(&pool)
        .await?;
    assert_eq!(after, before, "the stored data does not change");
    let stored: Value = sqlx::query_scalar("SELECT settings FROM sim_run")
        .fetch_one(&pool)
        .await?;
    assert_eq!(stored["policies"][0]["vendor_choice"], "stored");
    assert_eq!(stored["policies"][1]["vendor_choice"], "cheapest");
    assert_eq!(
        stored["event_variants"]["vendor_performance"],
        json!([true])
    );

    // The pump needs a shell, so its vendor changes with the choice.
    let rows: Vec<(i32, bool, i32, i64, Decimal)> = sqlx::query_as(
        "SELECT policy_number, vendor_id = $1, sold_items, (SELECT sum(n) FROM unnest(orders) n),
                (SELECT sum(n) FROM unnest(purchase_value) n)
         FROM sim_vendor_result ORDER BY 1, 2",
    )
    .bind(cheap)
    .fetch_all(&pool)
    .await?;
    assert_eq!(rows.len(), 4, "{rows:?}");
    assert_eq!((rows[1].2, rows[3].2), (0, 1), "{rows:?}");
    assert!(rows[3].3 > 0 && rows[3].4 > Decimal::ZERO, "{rows:?}");
    assert!(rows[1].3 < rows[3].3, "{rows:?}");

    let answer = values(
        &pool,
        id,
        "vendor_orders,vendor_purchase_value,vendor_sold_items",
    )
    .await?;
    let members = &answer["dimensions"][1]["members"];
    let names = members.as_array().ok_or("members")?.iter();
    assert!(
        names.clone().any(|row| row["label"] == "test-cheap"),
        "{members}"
    );
    let mean = |policy: usize| Decimal::from(rows[2 * policy + 1].3) / Decimal::TWO;
    let of_cheap = answer["rows"].as_array().ok_or("rows")?.iter();
    let of_cheap = of_cheap.filter(|row| row["by"]["vendor"] == json!(cheap.to_string()));
    let orders = of_cheap.map(|row| row["values"]["vendor_orders"]["mean"].clone());
    let expected = [mean(0), mean(1)].map(|value| json!(value.normalize().to_string()));
    assert_eq!(orders.collect::<Vec<_>>(), expected);
    let vary = json!({"start_date": "2026-01-05", "days": 5, "policies": [{"name": "a"}],
        "vary": [{"place": "policy", "setting": "vendor_choice", "values": ["cheapest", "fastest"]}]});
    let varied = complete_settings(&pool, parse_settings(&vary)?).await?;
    let choices = varied
        .run
        .policies
        .iter()
        .map(|policy| policy.vendor_choice);
    let choices: Vec<_> = choices.collect();
    assert!(choices.contains(&VendorChoice::Cheapest) && choices.contains(&VendorChoice::Fastest));

    let rates =
        "vendor_on_time_pct,vendor_average_days_late,vendor_price_difference,vendor_stock_value";
    let answer = values(&pool, id, rates).await?;
    assert_eq!(answer["rows"].as_array().map(Vec::len), Some(4), "{answer}");

    // An old run has no such rows, so it does not have these metrics.
    sqlx::raw_sql(
        "ALTER TABLE sim_vendor_result DISABLE TRIGGER USER; DELETE FROM sim_vendor_result",
    )
    .execute(&pool)
    .await?;
    let list = json!(list_metrics(&pool, Some(id)).await?);
    let metrics = list["metrics"].as_array().ok_or("metrics")?.iter();
    let own = metrics.filter(|row| {
        row["key"]
            .as_str()
            .is_some_and(|key| key.starts_with("vendor_"))
    });
    let own: Vec<_> = own.collect();
    assert_eq!(own.len(), 7);
    for row in own {
        assert_eq!(row["available"], false, "{row}");
        assert_eq!(row["reason"], "This run has no values of vendors.");
    }
    Ok(())
}

#[test]
fn wrong_choices_and_events_have_a_fault() {
    let document = |choice: &str, variants: Value| {
        json!({"start_date": "2026-01-05", "event_variants": variants,
               "policies": [{"name": "a", "vendor_choice": choice}]})
    };
    let good = json!({"vendor_performance": [true], "vendor_outages": [
        {"mean_days_between": "180", "days": {"low": "3", "high": "21"}, "distribution": "long_tail"}
    ]});
    let read = parse_settings(&document("fastest", good)).map(|read| read.run);
    let run = read.ok();
    assert_eq!(
        run.as_ref().map(|run| run.policies[0].vendor_choice),
        Some(VendorChoice::Fastest)
    );
    assert_eq!(
        run.map(|run| run.event_variants.vendor_outages.len()),
        Some(1)
    );
    let wrong = json!({"vendor_performance": [false], "vendor_outages": [
        {"mean_days_between": "0.5", "days": {"low": "3", "high": "2"}}
    ]});
    let error = parse_settings(&document("best", wrong)).err();
    let faults = error.iter().flat_map(|error| error.setting_faults());
    let faults: Vec<_> = faults.map(ToString::to_string).collect();
    assert_eq!(
        faults,
        [
            "policies[0].vendor_choice must be one of: stored, cheapest, fastest, most_reliable",
            "event_variants.vendor_performance must be [true] or empty",
            "event_variants.vendor_outages[0].mean_days_between must be from 1 to 100000",
            "event_variants.vendor_outages[0].days low must not be above high",
        ]
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_open_purchase_without_a_source_and_a_unit_cost_can_start(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    // The vendor of the open purchase has no source any more, and only the other one has a price.
    let other = f.west.vendor("other", None).await?;
    sqlx::query("UPDATE item_source SET vendor_id = $2, unit_cost = 3.5 WHERE item_id = $1")
        .bind(f.shell)
        .bind(other)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE item SET unit_cost = NULL WHERE id = $1")
        .bind(f.shell)
        .execute(&pool)
        .await?;
    let run = settings(14, &["one"]);
    let mut document =
        json!({"start_date": run.start_date, "warm_up_days": 0, "days": 14, "max_extra_days": 0});
    document["policies"] = json!(run.policies);
    let answer = check_settings(&pool, &document).await?;
    assert!(answer.can_start, "{:?}", answer.errors);
    let run = start_run(&pool, parse_settings(&document)?).await?;
    run.complete(|_| {}).await?;
    // The estimated cost of the item is the price of the other vendor.
    let costs: Vec<Decimal> =
        sqlx::query_scalar("SELECT run_cost FROM sim_item_cost WHERE item_id = $1")
            .bind(f.shell)
            .fetch_all(&pool)
            .await?;
    assert_eq!(costs, [decimal("3.5")]);
    Ok(())
}

use std::collections::BTreeSet;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::time::sleep;

use super::{
    CLEAR, CONVERT, FIRM, changed, demo, filled, plan, post, preview_and_clear, schedule, state,
};

/// The six types of orders, in the order of the document.
pub const ALL: [&str; 6] = ["sales", "forecast", "purchase", "work", "transfer", "firm"];

const SALES: [&str; 3] = [
    "sales_order",
    "sales_order_line",
    "sales_order_line_release",
];
const PURCHASES: [&str; 3] = [
    "purchase_order",
    "purchase_order_line",
    "purchase_order_line_release",
];
const TRANSFERS: [&str; 2] = ["transfer_order", "transfer_order_line"];
const WORK: [&str; 6] = [
    "work_order",
    "work_order_operation",
    "work_order_operation_line",
    "sched_work_order_operation_policy",
    "sched_work_order_operation_resource_req",
    "sched_work_order_operation_req_capability",
];
const FIRM_TABLES: [&str; 2] = ["mrp_firm_planned_order", "mrp_firm_planned_order_line"];
const RECEIPTS: [&str; 2] = ["receipt", "receipt_line"];
const EXECUTIONS: [&str; 2] = ["production_execution", "production_execution_operation"];
const RESERVATIONS: [&str; 2] = ["allocation", "allocation_line"];

/// Tables that each clear changes: the results, the control rows and the dates of the firm
/// orders that stay.
fn plans() -> BTreeSet<String> {
    let groups = wamn_planning_api::clear_groups();
    let plans = groups.into_iter().filter(|(group, _)| *group == "plans");
    let plans = plans.flat_map(|(_, tables)| tables);
    let headers = [
        "mrp_run",
        "sched_run",
        "mrp_planning_control",
        "sched_planning_control",
        "mrp_firm_planned_order",
    ];
    plans.chain(headers).map(str::to_owned).collect()
}

async fn count(pool: &PgPool, rows: &str) -> Result<i64> {
    let sql = format!("SELECT count(*) FROM {rows}");
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .fetch_one(pool)
        .await?)
}

// Tests 4, 5 and 6 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn a_clear_of_all_orders_keeps_items_stock_and_simulations(pool: PgPool) -> Result<()> {
    filled(&pool).await?;
    let before = state(&pool).await?;
    let stock = "SELECT string_agg(id || quantity, ',' ORDER BY id) FROM inventory
                 WHERE work_order_operation_id IS NULL";
    let on_hand: String = sqlx::query_scalar(stock).fetch_one(&pool).await?;
    let done = preview_and_clear(&pool, &json!({"clear": "orders", "types": ALL})).await?;
    assert_eq!(
        done["goes"],
        json!({"sales_orders": 2, "forecasts": 1, "purchase_orders": 3, "work_orders": 2,
               "transfer_orders": 1, "firm_orders": 6, "receipts": 2, "production_records": 2,
               "reservations": 4, "stock": 0, "stock_in_process": 2, "lots": 0, "mrp_runs": 2,
               "schedules": 1, "simulations": 0, "items": 0, "boms": 0, "sites": 0,
               "work_centers": 0, "customers": 0, "vendors": 0, "data_sets": 0})
    );
    assert_eq!(done["stays"]["stock"], 4);
    assert_eq!(done["stays"]["simulations"], 1);

    let mut expected = plans();
    let tables = [
        &SALES[..],
        &PURCHASES,
        &TRANSFERS,
        &WORK,
        &FIRM_TABLES,
        &RECEIPTS,
        &EXECUTIONS,
        &RESERVATIONS,
    ];
    expected.extend(tables.concat().into_iter().map(str::to_owned));
    expected.extend(["demand_forecast", "inventory"].map(str::to_owned));
    let after = state(&pool).await?;
    let unexpected: Vec<_> = changed(&before, &after)
        .into_iter()
        .filter(|table| !expected.contains(table))
        .collect();
    assert_eq!(unexpected, [""; 0]);
    let left: String = sqlx::query_scalar(stock).fetch_one(&pool).await?;
    assert_eq!(left, on_hand);
    assert_eq!(
        count(&pool, "inventory WHERE parent_inventory_id IS NOT NULL").await?,
        0
    );
    for table in tables.concat() {
        assert_eq!(count(&pool, table).await?, 0, "{table}");
    }

    // The next plan needs nothing, because there is no order.
    let run = plan(&pool).await?;
    assert_eq!(
        (&run["status"], &run["counts"]["planned_orders"]),
        (&json!("published"), &json!(0))
    );
    schedule(&pool).await?;
    // A repeated clear by types is safe.
    let again = json!({"clear": "orders", "types": ALL, "confirm": true});
    let again = post(&pool, CLEAR, again, 200).await?;
    assert_eq!(
        (&again["goes"]["mrp_runs"], &again["goes"]["sales_orders"]),
        (&json!(1), &json!(0))
    );
    Ok(())
}

// The two choices of a clear of orders.
#[sqlx::test(migrations = "../../migrations")]
async fn stock_and_simulations_go_only_on_request(pool: PgPool) -> Result<()> {
    filled(&pool).await?;
    let mut types = ALL.to_vec();
    types.push("stock");
    // A repeated type counts once.
    types.push("sales");
    let request = json!({"clear": "orders", "types": types, "simulations": true});
    let done = preview_and_clear(&pool, &request).await?;
    for (name, count) in [
        ("stock", 4),
        ("stock_in_process", 2),
        ("lots", 1),
        ("simulations", 1),
    ] {
        assert_eq!(done["goes"][name], count, "{name}");
        assert_eq!(done["stays"][name], 0, "{name}");
    }
    assert_eq!(done["stays"]["items"], 4);
    Ok(())
}

// Test 7 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn one_type_leaves_the_others_alone(pool: PgPool) -> Result<()> {
    // Each type with the tables that it may change and the numbers that go with it.
    let cases: [(&str, Vec<&str>, Value); 7] = [
        (
            "sales",
            [&SALES[..], &["allocation_line"]].concat(),
            json!({"reservations": 1}),
        ),
        ("forecast", vec!["demand_forecast"], json!({})),
        (
            "purchase",
            [&PURCHASES[..], &FIRM_TABLES, &RECEIPTS, &RESERVATIONS].concat(),
            json!({"firm_orders": 2, "receipts": 1, "reservations": 2}),
        ),
        (
            "work",
            [
                &WORK[..],
                &FIRM_TABLES,
                &EXECUTIONS,
                &RESERVATIONS,
                &["inventory"],
            ]
            .concat(),
            json!({"firm_orders": 2, "production_records": 2, "reservations": 3,
                   "stock_in_process": 2}),
        ),
        (
            "transfer",
            [&TRANSFERS[..], &FIRM_TABLES, &RECEIPTS, &RESERVATIONS].concat(),
            json!({"firm_orders": 1, "receipts": 1, "reservations": 2}),
        ),
        ("firm", FIRM_TABLES.to_vec(), json!({})),
        (
            "stock",
            vec!["inventory", "lot", "allocation_line"],
            json!({"reservations": 1}),
        ),
    ];
    let own = |name: &str| match name {
        "sales" => json!({"sales_orders": 2}),
        "forecast" => json!({"forecasts": 1}),
        "purchase" => json!({"purchase_orders": 3}),
        "work" => json!({"work_orders": 2}),
        "transfer" => json!({"transfer_orders": 1}),
        "firm" => json!({"firm_orders": 6}),
        _ => json!({"stock": 4, "stock_in_process": 2, "lots": 1}),
    };
    for (name, tables, others) in cases {
        filled(&pool).await?;
        let before = state(&pool).await?;
        let request = json!({"clear": "orders", "types": [name]});
        let done = preview_and_clear(&pool, &request).await?;
        let mut expected = own(name);
        let expected = expected.as_object_mut().context("counts")?;
        expected.extend(others.as_object().context("counts")?.clone());
        expected.insert("mrp_runs".into(), json!(2));
        expected.insert("schedules".into(), json!(1));
        let goes = done["goes"].as_object().context("goes")?.iter();
        let goes = goes.filter(|(_, count)| **count != 0);
        let goes: serde_json::Map<_, _> = goes.map(|(n, c)| (n.clone(), c.clone())).collect();
        assert_eq!(&goes, expected, "{name}");
        let mut allowed = plans();
        allowed.extend(tables.iter().map(|table| (*table).to_owned()));
        let found = changed(&before, &state(&pool).await?);
        let other: Vec<_> = found
            .iter()
            .filter(|table| !allowed.contains(*table))
            .collect();
        assert!(other.is_empty(), "{name} changed {other:?}");
        assert!(found.iter().any(|table| table == tables[0]), "{name}");
        // The rest is still a valid plan and a valid schedule.
        plan(&pool).await?;
        schedule(&pool).await?;
        post(
            &pool,
            CLEAR,
            json!({"clear": "everything", "confirm": true}),
            200,
        )
        .await?;
    }
    Ok(())
}

// Test 10 of the design for orders.
#[sqlx::test(migrations = "../../migrations")]
async fn a_wrong_request_for_orders_deletes_nothing(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    plan(&pool).await?;
    let before = state(&pool).await?;
    for (body, status) in [
        (json!({"clear": "orders"}), 422),
        (json!({"clear": "orders", "simulations": true}), 422),
        (json!({"clear": "orders", "types": null}), 400),
        (json!({"clear": "orders", "types": []}), 400),
        (json!({"clear": "orders", "types": "sales"}), 400),
        (json!({"clear": "orders", "types": ["sales", "item"]}), 400),
        (
            json!({"clear": "orders", "types": ["sales"], "simulations": null}),
            400,
        ),
        (json!({"clear": "all_items", "types": ["sales"]}), 422),
        (json!({"clear": "everything", "simulations": true}), 422),
        (json!({"clear": "everything", "simulations": false}), 422),
        (json!({"clear": "items", "types": ["sales"]}), 422),
    ] {
        let mut body = body;
        body["confirm"] = json!(true);
        post(&pool, CLEAR, body, status).await?;
    }
    assert_eq!(changed(&before, &state(&pool).await?), [""; 0]);
    Ok(())
}

// Test 26 of the design for firming and converting. Both take the lock of the plan first.
#[sqlx::test(migrations = "../../migrations")]
async fn a_conversion_and_a_clear_leave_no_part_of_an_order(pool: PgPool) -> Result<()> {
    let clear = json!({"clear": "orders", "types": ALL, "confirm": true});
    for round in 0..4 {
        demo(&pool).await?;
        let run = plan(&pool).await?["run_id"].clone();
        post(&pool, FIRM, json!({"run": run, "filters": {}}), 200).await?;
        let convert = post(&pool, CONVERT, json!({"filters": {}}), 200);
        let clear = async {
            sleep(Duration::from_millis(20 * round)).await;
            post(&pool, CLEAR, clear.clone(), 200).await
        };
        let (converted, cleared) = tokio::join!(convert, clear);
        let converted = converted?;
        assert_eq!(cleared?["goes"]["sales_orders"], 2);
        let (done, failed) = (converted["done"].as_i64(), converted["failed"].as_i64());
        assert_eq!(
            done.zip(failed).map(|(done, failed)| done + failed),
            Some(6)
        );
        for table in [&FIRM_TABLES[..], &PURCHASES, &TRANSFERS, &WORK].concat() {
            assert_eq!(count(&pool, table).await?, 0, "{table}");
        }
    }
    Ok(())
}

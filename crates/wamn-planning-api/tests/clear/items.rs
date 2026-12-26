//! A clear of selected items.

use anyhow::{Context, Result};
use serde_json::json;
use sqlx::PgPool;

use super::{CLEAR, IMPORT, filled, plan, post, preview_and_clear, small_demo};

#[sqlx::test(migrations = "../../migrations")]
async fn two_items_go_with_their_products_and_orders(pool: PgPool) -> Result<()> {
    filled(&pool).await?;
    // A second product that uses none of the two items, with its own part and sales order.
    let mut other = small_demo()?;
    for table in ["item", "item_planning_policy", "item_source"] {
        let rows = other[table].as_array().context("rows")?;
        let row = rows
            .iter()
            .find(|row| row["number"] == "SHAFT" || row["item"] == "SHAFT");
        let mut row = row.context("shaft")?.clone();
        row[if table == "item" { "number" } else { "item" }] = json!("VALVE");
        other[table] = json!([row]);
    }
    let mut line = other["sales_order_line"][1].clone();
    for (field, value) in [
        ("sales_order", "SO-V"),
        ("number", "SO-V-1"),
        ("item", "VALVE"),
    ] {
        line[field] = json!(value);
    }
    let mut order = other["sales_order"][1].clone();
    (order["number"], order["site_location"]) = (json!("SO-V"), json!("PLANT"));
    let valve = json!({"item": other["item"], "item_source": other["item_source"],
        "item_planning_policy": other["item_planning_policy"],
        "sales_order": [order], "sales_order_line": [line]});
    post(&pool, IMPORT, valve, 200).await?;

    // The shaft is in the rotor and the rotor is in the pump. The bearing is in the pump too.
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT id::text FROM item WHERE number IN ('SHAFT', 'BEARING')")
            .fetch_all(&pool)
            .await?;
    let selected = json!({"clear": "items", "ids": ids});
    let preview = post(&pool, CLEAR, selected.clone(), 200).await?;
    assert_eq!(
        preview["items_by_bom"],
        json!({"total": 2, "numbers": ["PUMP", "ROTOR"]})
    );
    // Repeats the preview, clears and compares the numbers of both.
    let by_filter = json!({"clear": "items", "filters": {"number": ["SHAFT", "BEARING"]}});
    let done = preview_and_clear(&pool, &by_filter).await?;
    assert_eq!(done["goes"], preview["goes"]);
    for (name, goes, stays) in [
        ("items", 4, 1),
        ("boms", 2, 0),
        ("sales_orders", 2, 1),
        ("work_orders", 2, 0),
        ("purchase_orders", 3, 0),
        ("firm_orders", 6, 0),
        ("reservations", 4, 0),
        ("simulations", 1, 0),
        ("sites", 0, 2),
    ] {
        assert_eq!(
            (&done["goes"][name], &done["stays"][name]),
            (&json!(goes), &json!(stays)),
            "{name}"
        );
    }
    let run = plan(&pool).await?;
    assert_eq!(
        (&run["status"], &run["counts"]["planned_orders"]),
        (&json!("published"), &json!(1))
    );
    post(&pool, CLEAR, selected, 404).await?;
    Ok(())
}

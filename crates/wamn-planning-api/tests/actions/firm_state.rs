use super::{call, common, convert, demo, firm, get, plan, post, rows};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::PgPool;

const PAGE: &str = "/api/mrp/table/mrp_planned_order";
const EXPORT: &str = "/api/mrp/export/mrp_planned_order";
const FIRM: &str = "/api/mrp/planned-order/firm";
const TYPES: [&str; 3] = ["purchase", "work", "transfer"];

async fn setup(pool: &PgPool) -> Result<(Value, Vec<Value>)> {
    demo(pool).await?;
    planned_orders(pool).await
}

async fn split_orders(pool: &PgPool) -> Result<(Value, Vec<Value>)> {
    demo(pool).await?;
    // The demo needs ten pumps. Split the demand into lots of 3, 3, 3 and 1.
    sqlx::query("UPDATE item_source SET max_order_qty=3")
        .execute(pool)
        .await?;
    planned_orders(pool).await
}

async fn planned_orders(pool: &PgPool) -> Result<(Value, Vec<Value>)> {
    let run = plan(pool).await?["run_id"].clone();
    let doc = get(pool, "/api/mrp").await?;
    let orders = rows(&doc, "mrp_planned_order")?.to_vec();
    assert!(orders.len() >= 5);
    assert!(orders.iter().all(|o| o.get("firm_status").is_none()));
    Ok((run, orders))
}

fn id(order: &Value) -> Result<&str> {
    order["id"].as_str().context("Missing order id")
}

#[sqlx::test(migrations = "../../migrations")]
async fn status_filters_groups_and_sorts_include_old_run_claims(pool: PgPool) -> Result<()> {
    let (run, orders) = setup(&pool).await?;
    let mut claims = Vec::new();
    for order in &orders[..3] {
        claims.push(post(&pool, &firm(id(order)?), json!({}), 200).await?);
    }
    post(&pool, &convert(id(&claims[1])?), json!({}), 200).await?;
    sqlx::query("UPDATE mrp_firm_planned_order SET status='cancelled' WHERE id=$1::text::uuid")
        .bind(id(&claims[2])?)
        .execute(&pool)
        .await?;
    plan(&pool).await?;
    let path = format!("{PAGE}?run={}", run.as_str().context("Missing run")?);
    let plain = get(&pool, &path).await?;
    let total = orders.len();
    assert_eq!(plain["total"], total);
    let all = get(
        &pool,
        &format!("{path}&firm_status=not_firmed,firmed,converted,cancelled"),
    )
    .await?;
    assert_eq!(all, plain);
    let groups = get(&pool, &format!("{path}&group_by=firm_status")).await?;
    assert_eq!(groups["total"], 4);
    let filtered = get(
        &pool,
        &format!("{path}&group_by=firm_status&firm_status=converted,firmed&sort=-firm_status"),
    )
    .await?;
    assert_eq!(filtered["total"], 2);
    assert_eq!(
        filtered["rows"],
        json!([groups["rows"][2], groups["rows"][1]])
    );
    let mut asc = vec![2, 1, 0];
    asc.extend(3..total);
    let mut desc: Vec<_> = (3..total).collect();
    desc.extend([0, 1, 2]);
    for (sort, expected) in [("firm_status", asc), ("-firm_status", desc)] {
        let sorted = get(&pool, &format!("{path}&sort={sort}")).await?;
        assert_eq!(sorted["total"], total);
        assert_eq!(
            rows(&sorted, "rows")?
                .iter()
                .map(id)
                .collect::<Result<Vec<_>>>()?,
            expected
                .into_iter()
                .map(|i| id(&orders[i]))
                .collect::<Result<Vec<_>>>()?
        );
    }
    for (index, (status, expected)) in [
        ("cancelled", &orders[2..3]),
        ("converted", &orders[1..2]),
        ("firmed", &orders[..1]),
        ("not_firmed", &orders[3..]),
    ]
    .into_iter()
    .enumerate()
    {
        let page = get(&pool, &format!("{path}&firm_status={status}")).await?;
        assert_eq!(page["total"], expected.len());
        assert_eq!(groups["rows"][index]["firm_status"], status);
        assert_eq!(groups["rows"][index]["count"], expected.len());
        assert_eq!(rows(&page, "rows")?.len(), expected.len());
        for (row, order) in rows(&page, "rows")?.iter().zip(expected) {
            assert_eq!(row["firm_status"], status);
            assert_eq!(id(row)?, id(order)?);
            if status == "not_firmed" {
                assert_eq!(row.get("firm_planned_order.id"), Some(&Value::Null));
            }
        }
    }
    let pair = get(
        &pool,
        &format!("{path}&firm_status=firmed,converted&limit=1&offset=1"),
    )
    .await?;
    assert_eq!(pair["total"], 2);
    assert_eq!(pair["rows"][0]["id"], orders[1]["id"]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn unknown_status_is_a_bad_parameter_everywhere(pool: PgPool) -> Result<()> {
    let (run, _) = setup(&pool).await?;
    let bad = json!({"firm_status":["firmed","unknown"]});
    for error in [
        call(
            &pool,
            "GET",
            &format!("{PAGE}?firm_status=firmed,unknown"),
            &[],
            400,
        )
        .await?,
        call(
            &pool,
            "GET",
            &format!("{EXPORT}?firm_status=unknown"),
            &[],
            400,
        )
        .await?,
        post(&pool, EXPORT, bad.clone(), 400).await?,
        post(&pool, FIRM, json!({"run":run,"filters":bad}), 400).await?,
    ] {
        assert_eq!(error["message"], "Invalid parameter firm_status.");
    }
    assert_eq!(
        get(&pool, &format!("{PAGE}?firm_status=firmed")).await?["total"],
        0
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn converted_links_match_operations_and_selected_csv_columns(pool: PgPool) -> Result<()> {
    let (_, orders) = split_orders(&pool).await?;
    let mut claims = Vec::new();
    for order in orders.iter().rev() {
        let claim = post(&pool, &firm(id(order)?), json!({}), 200).await?;
        let converted = post(&pool, &convert(id(&claim)?), json!({}), 200).await?;
        claims.push((claim, converted));
    }
    claims.reverse();
    let mut firm_order = claims
        .iter()
        .map(|(claim, _)| {
            Ok((
                id(claim)?,
                claim["origin_planned_order_id"]
                    .as_str()
                    .context("Missing origin ID")?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    firm_order.sort();
    let expected_ids: Vec<_> = firm_order.iter().map(|&(_, origin)| origin).collect();
    assert_ne!(
        expected_ids,
        orders.iter().map(id).collect::<Result<Vec<_>>>()?
    );
    // For each type, number the first three converted IDs B, A, C. Neither
    // planned ID order nor converted ID order gives alphabetical order.
    for ty in TYPES {
        let mut ids: Vec<_> = claims
            .iter()
            .filter(|(claim, _)| claim["order_type"] == ty)
            .map(|(_, converted)| {
                converted["order_id"]
                    .as_str()
                    .context("Missing converted ID")
            })
            .collect::<Result<_>>()?;
        ids.sort();
        assert!(ids.len() >= 3, "{ty}");
        let sql = format!("UPDATE {ty}_order SET number=$2 WHERE id=$1::text::uuid");
        for (order_id, number) in ids.iter().zip(["B", "A", "C"]) {
            let result = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                .bind(order_id)
                .bind(number)
                .execute(&pool)
                .await?;
            assert_eq!(result.rows_affected(), 1);
        }
    }
    let ops = get(&pool, "/api/operations").await?;
    let page = get(&pool, PAGE).await?;
    let data = rows(&page, "rows")?;
    assert_eq!(data.len(), orders.len());
    let mut columns = vec!["firm_status".to_owned(), "firm_planned_order.id".to_owned()];
    for ty in TYPES {
        assert!(orders.iter().any(|row| row["order_type"] == ty));
        columns.push(format!("converted_{ty}_order.id"));
        columns.push(format!("converted_{ty}_order.number"));
    }
    for (row, (claim, converted)) in data.iter().zip(&claims) {
        assert_eq!(row["id"], claim["origin_planned_order_id"]);
        assert_eq!(row["firm_status"], "converted");
        assert_eq!(row["firm_planned_order.id"], claim["id"]);
        for ty in TYPES {
            let key = format!("converted_{ty}_order");
            if row["order_type"] == ty {
                let op = rows(&ops, &format!("{ty}_order"))?
                    .iter()
                    .find(|o| o["id"] == converted["order_id"])
                    .context("Missing converted order")?;
                assert!(op["number"].is_string());
                for col in ["id", "number"] {
                    assert_eq!(row[format!("{key}.{col}")], op[col]);
                }
            } else {
                for col in ["id", "number"] {
                    assert_eq!(row.get(format!("{key}.{col}")), Some(&Value::Null));
                }
            }
        }
    }
    for key in columns
        .iter()
        .filter(|k| k.ends_with(".number") || *k == "firm_planned_order.id")
    {
        for sign in ["", "-"] {
            let sorted = get(&pool, &format!("{PAGE}?sort={sign}{key}")).await?;
            let mut expected = data.to_vec();
            expected.sort_by(|a, b| match (a[key].as_str(), b[key].as_str()) {
                (Some(a), Some(b)) if sign == "-" => b.cmp(a),
                (a, b) => b.is_some().cmp(&a.is_some()).then(a.cmp(&b)),
            });
            assert_eq!(rows(&sorted, "rows")?, expected);
        }
    }
    check_csv(&pool, &columns, &expected_ids).await?;
    let excluded = common::request(
        &pool,
        "POST",
        EXPORT,
        "application/json",
        br#"{"columns":["firm_status"],"firm_status":"not_firmed"}"#,
    )
    .await?;
    assert_eq!(excluded.status, 200);
    assert_eq!(excluded.body.trim(), "firm_status");
    let default = common::request(
        &pool,
        "GET",
        &format!("{EXPORT}?firm_status=not_firmed"),
        "",
        &[],
    )
    .await?;
    assert_eq!(default.status, 200);
    assert_eq!(default.body.lines().count(), 1);
    assert!(
        !default
            .body
            .split(',')
            .any(|name| columns.iter().any(|k| k == name.trim()))
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn csv_includes_both_selected_states_and_omits_unfirmed_orders(pool: PgPool) -> Result<()> {
    let (_, orders) = setup(&pool).await?;
    let firmed = id(&orders[2])?;
    let converted = id(&orders[0])?;
    post(&pool, &firm(firmed), json!({}), 200).await?;
    let claim = post(&pool, &firm(converted), json!({}), 200).await?;
    post(&pool, &convert(id(&claim)?), json!({}), 200).await?;

    check_csv(
        &pool,
        &["firm_status".into(), "firm_planned_order.id".into()],
        &[firmed, converted],
    )
    .await
}

async fn check_csv(pool: &PgPool, labels: &[String], expected_ids: &[&str]) -> Result<()> {
    let mut columns = vec!["id".to_owned()];
    columns.extend_from_slice(labels);
    let get_csv = common::request(
        pool,
        "GET",
        &format!(
            "{EXPORT}?columns={}&firm_status=converted,firmed&sort=firm_planned_order.id",
            columns.join(",")
        ),
        "",
        &[],
    )
    .await?;
    let body = json!({"columns":columns,"firm_status":["converted","firmed"],"sort":"firm_planned_order.id"});
    let post_csv = common::request(
        pool,
        "POST",
        EXPORT,
        "application/json",
        &serde_json::to_vec(&body)?,
    )
    .await?;
    assert_eq!(get_csv.status, 200);
    assert_eq!(post_csv.status, 200);
    assert_eq!(get_csv.body, post_csv.body);
    let mut reader = csv::Reader::from_reader(get_csv.body.as_bytes());
    assert_eq!(reader.headers()?.iter().collect::<Vec<_>>(), columns);
    let records = reader.records().collect::<csv::Result<Vec<_>>>()?;
    assert_eq!(
        records.iter().map(|record| &record[0]).collect::<Vec<_>>(),
        expected_ids
    );
    let sorted = get(
        pool,
        &format!("{PAGE}?firm_status=converted,firmed&sort=firm_planned_order.id"),
    )
    .await?;
    assert_eq!(rows(&sorted, "rows")?.len(), records.len());
    for (record, row) in records.iter().zip(rows(&sorted, "rows")?) {
        for (key, cell) in columns.iter().zip(record) {
            assert_eq!(cell, row[key].as_str().unwrap_or_default());
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn shrinking_selection_visits_each_planned_order_once(pool: PgPool) -> Result<()> {
    let (run, orders) = split_orders(&pool).await?;
    // Only transfers go to DC. A full transfer fails just the site search,
    // and a small order at the plant fails just the quantity bound.
    let mut ids = Vec::new();
    let mut excluded = Vec::new();
    let mut search_only = false;
    let mut quantity_only = false;
    for order in &orders {
        let plant = order["order_type"] != "transfer";
        let full = order["quantity"] == "3";
        if plant && full {
            ids.push(id(order)?);
        } else {
            search_only |= !plant && full;
            quantity_only |= plant && !full;
            excluded.push(id(order)?);
        }
    }
    assert!(search_only && quantity_only);
    assert!(ids.len() >= 5);
    // Leave a gap in the eligible IDs before the first part.
    post(&pool, &firm(ids.remove(1)), json!({}), 200).await?;
    let mut input = json!({
        "run":run, "limit":1,
        "filters":{"firm_status":"not_firmed","quantity_from":3,
            "search":"plant","search_in":"site_location.name"}
    });
    let query = "firm_status=not_firmed&quantity_from=3&search=plant&search_in=site_location.name";
    let selected = get(&pool, &format!("{PAGE}?{query}")).await?;
    assert_eq!(selected["total"], ids.len());
    let expected = rows(&selected, "rows")?;
    assert_eq!(expected.iter().map(id).collect::<Result<Vec<_>>>()?, ids);
    for (index, order) in expected.iter().enumerate() {
        let part = post(&pool, FIRM, input.clone(), 200).await?;
        assert_eq!(part["selected"], 1);
        assert_eq!(part["done"], 1);
        assert_eq!(part["already_done"], 0);
        assert_eq!(part["failed"], 0);
        let remaining = &expected[index + 1..];
        assert_eq!(part["remaining"], remaining.len());
        let left = get(&pool, &format!("{PAGE}?{query}")).await?;
        assert_eq!(left["total"], remaining.len());
        assert_eq!(rows(&left, "rows")?, remaining);
        if remaining.is_empty() {
            assert_eq!(part.get("next_after"), Some(&Value::Null));
        } else {
            assert_eq!(part["next_after"], order["id"]);
            input["after"] = part["next_after"].clone();
        }
    }
    let untouched = get(&pool, &format!("{PAGE}?firm_status=not_firmed")).await?;
    assert_eq!(
        rows(&untouched, "rows")?
            .iter()
            .map(id)
            .collect::<Result<Vec<_>>>()?,
        excluded
    );
    Ok(())
}

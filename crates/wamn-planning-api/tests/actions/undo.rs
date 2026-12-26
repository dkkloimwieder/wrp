use super::bulk::{fail_next_connection, ids};
use super::{MRP, SCHEDULE, SNAPSHOT, call, common, convert, demo, firm, get, plan, post, rows};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const FIRM: &str = "/api/mrp/planned-order/firm";
const CONVERT: &str = "/api/mrp/firm-planned-order/convert";
const UNFIRM: &str = "/api/mrp/firm-planned-order/unfirm";

/// Firms the complete plan and returns the ID of the run and of each firm order.
async fn firmed(pool: &PgPool) -> Result<(Value, Vec<String>)> {
    demo(pool).await?;
    let run = plan(pool).await?["run_id"].clone();
    let part = post(pool, FIRM, json!({"run":run,"filters":{}}), 200).await?;
    assert_eq!(part["failed"], 0);
    let orders = ids(pool, "mrp_firm_planned_order").await?;
    assert_eq!(part["done"], orders.len());
    assert!(orders.len() > 4);
    Ok((run, orders))
}

async fn with_status(pool: &PgPool, status: &str) -> Result<Value> {
    let path = format!("/api/mrp/table/mrp_firm_planned_order?status={status}");
    Ok(get(pool, &path).await?["total"].clone())
}

// Test 20 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn parts_visit_each_firm_order_once(pool: PgPool) -> Result<()> {
    let (run, orders) = firmed(&pool).await?;
    // The first part has only orders that the service refuses.
    post(&pool, CONVERT, json!({"ids":&orders[..2]}), 200).await?;
    let mut input = json!({"run":run,"filters":{},"limit":2});
    let mut count = 0;
    while count < orders.len() {
        let part = post(&pool, UNFIRM, input.clone(), 200).await?;
        let size = 2.min(orders.len() - count);
        assert_eq!(part["selected"], size);
        assert_eq!(part["done"], if count == 0 { 0 } else { size });
        assert_eq!(part["failed"], if count == 0 { size } else { 0 });
        assert_eq!(part["already_done"], 0);
        count += size;
        assert_eq!(part["remaining"], orders.len() - count);
        let next = if count < orders.len() {
            json!(orders[count - 1])
        } else {
            Value::Null
        };
        assert_eq!(part.get("next_after"), Some(&next));
        input["after"] = next;
    }
    assert_eq!(with_status(&pool, "cancelled").await?, orders.len() - 2);

    // The filter finds only firmed orders, and now there are none.
    let none = post(&pool, UNFIRM, json!({"filters":{"status":"firmed"}}), 200).await?;
    assert_eq!(
        none,
        json!({"selected":0,"done":0,"already_done":0,"failed":0,"failures":[],
               "next_after":null,"remaining":0})
    );
    let again = post(&pool, UNFIRM, json!({"ids":&orders[2..]}), 200).await?;
    assert_eq!(
        again,
        json!({"selected":orders.len()-2,"done":0,"already_done":orders.len()-2,"failed":0,
               "failures":[],"next_after":null})
    );
    Ok(())
}

// Test 21 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn invalid_selections_change_nothing(pool: PgPool) -> Result<()> {
    let (run, orders) = firmed(&pool).await?;
    let id = &orders[0];
    let mut many = vec![id.clone()];
    many.extend((0..1000).map(|i| Uuid::from_u128(u128::MAX - i).to_string()));
    let error = post(&pool, UNFIRM, json!({"ids":many}), 422).await?;
    assert_eq!(error["message"], "Send at most 1,000 distinct order IDs.");
    for body in [
        json!({}),
        json!({"ids":[]}),
        json!({"ids":[id,"oops"]}),
        json!({"ids":[id],"filters":{}}),
        json!({"ids":[id],"extra":true}),
        json!({"filters":{},"extra":true}),
        json!({"filters":{"firm_status":"firmed"}}),
        json!({"filters":{"search_in":"item.number"}}),
        json!({"filters":{},"after":"oops"}),
        json!({"run":null,"filters":{}}),
        json!({"run":run,"filters":{},"after":null}),
        json!({"filters":[]}),
        json!({"filters":{},"limit":0}),
        json!({"filters":{},"limit":1001}),
    ] {
        post(&pool, UNFIRM, body, 400).await?;
    }
    let body = json!({"ids":[id]}).to_string();
    let text = common::request(&pool, "POST", UNFIRM, "text/plain", body.as_bytes()).await?;
    assert_eq!(text.status, 415);
    call(&pool, "GET", UNFIRM, &[], 405).await?;
    assert_eq!(with_status(&pool, "firmed").await?, orders.len());

    let part = post(&pool, UNFIRM, json!({"ids":vec![id;1001]}), 200).await?;
    assert_eq!(part["selected"], 1);
    assert_eq!(part["done"], 1);
    Ok(())
}

// Test 22 of the design, for the reasons of an unfirming.
#[sqlx::test(migrations = "../../migrations")]
async fn each_refusal_has_a_code_a_reason_and_a_message(pool: PgPool) -> Result<()> {
    let (_, orders) = firmed(&pool).await?;
    let doc = get(&pool, "/api/mrp/table/mrp_firm_planned_order?sort=id").await?;
    let mut failures = Vec::new();
    for (order_type, letters) in [("purchase", "PO"), ("work", "WO"), ("transfer", "TO")] {
        let order = rows(&doc, "rows")?
            .iter()
            .find(|row| row["order_type"] == order_type)
            .context("The plan has each type")?;
        let id = order["id"].as_str().context("Missing ID")?;
        post(&pool, &convert(id), json!({}), 200).await?;
        failures.push(
            json!({"id":id,"code":"conflict","reason":"converted","message":format!(
                "Firm planned order {id} is converted to {order_type} order {letters}-{id}. \
                 Clear this order first."
            )}),
        );
    }
    failures.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    let missing = Uuid::max().to_string();
    failures.push(
        json!({"id":missing,"code":"not_found","reason":"unknown","message":format!(
            "Unknown firm planned order {missing}."
        )}),
    );
    let mut all = orders.clone();
    all.push(missing);
    let part = post(&pool, UNFIRM, json!({"ids":all}), 200).await?;
    assert_eq!(
        part,
        json!({"selected":orders.len()+1,"done":orders.len()-3,"already_done":0,"failed":4,
               "failures":failures,"next_after":null})
    );
    assert_eq!(with_status(&pool, "converted").await?, 3);
    Ok(())
}

// Section 9.3 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn cancelled_orders_can_be_firmed_again_by_their_status(pool: PgPool) -> Result<()> {
    let (run, orders) = firmed(&pool).await?;
    post(&pool, UNFIRM, json!({"ids":&orders[..3]}), 200).await?;
    let page = get(
        &pool,
        "/api/mrp/table/mrp_planned_order?firm_status=cancelled",
    )
    .await?;
    let found = rows(&page, "rows")?;
    assert_eq!(found.len(), 3);
    for row in found {
        let id = row["firm_planned_order.id"]
            .as_str()
            .context("Missing ID")?;
        assert!(orders[..3].iter().any(|order| order == id));
    }
    let planned = found[0]["id"].as_str().context("Missing ID")?;
    let single = post(&pool, &firm(planned), json!({}), 200).await?;
    assert_eq!(single["created"], true);
    assert_eq!(single["status"], "firmed");
    assert_eq!(single["id"], found[0]["firm_planned_order.id"]);
    let input = json!({"run":run,"filters":{"firm_status":["not_firmed","cancelled"]}});
    let part = post(&pool, FIRM, input.clone(), 200).await?;
    assert_eq!((&part["selected"], &part["done"]), (&json!(2), &json!(2)));
    assert_eq!(ids(&pool, "mrp_firm_planned_order").await?, orders);
    assert_eq!(with_status(&pool, "firmed").await?, orders.len());

    // Another run is published, so the old planned order stays cancelled.
    post(&pool, UNFIRM, json!({"ids":&orders[..1]}), 200).await?;
    plan(&pool).await?;
    let part = post(&pool, FIRM, input, 200).await?;
    assert_eq!((&part["done"], &part["failed"]), (&json!(0), &json!(1)));
    assert_eq!(part["failures"][0]["code"], "conflict");
    let message = part["failures"][0]["message"].as_str().context("Message")?;
    assert!(
        message.ends_with("does not belong to the authoritative run"),
        "{message}"
    );
    Ok(())
}

// Test 23 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn two_table_reads_show_that_the_plan_is_out_of_date(pool: PgPool) -> Result<()> {
    let (_, orders) = firmed(&pool).await?;
    plan(&pool).await?;
    let counters = async || -> Result<(i64, i64)> {
        let mut values = Vec::new();
        for (path, column) in [
            ("/api/mrp/table/mrp_planning_control", "last_firming_seq"),
            (
                "/api/mrp/table/mrp_run?status=published",
                "base_firming_seq",
            ),
        ] {
            // These reads have no limit for the size of the plan.
            let router = wamn_planning_api::router_with_run_limit(pool.clone(), 1);
            let reply = common::request_with_router(router, "GET", path, "", &[]).await?;
            ensure!(reply.status == 200, "{path} {}", reply.body);
            let doc: Value = serde_json::from_str(&reply.body)?;
            assert_eq!(doc["total"], 1);
            let value = &doc["rows"][0][column];
            let value = value.as_i64().map_or_else(
                || {
                    value
                        .as_str()
                        .context("Missing counter")?
                        .parse()
                        .context("Invalid counter")
                },
                Ok,
            )?;
            values.push(value);
        }
        Ok((values[0], values[1]))
    };
    let router = wamn_planning_api::router_with_run_limit(pool.clone(), 1);
    let whole = common::request_with_router(router, "GET", "/api/mrp", "", &[]).await?;
    assert_eq!(whole.status, 422);
    let (last, base) = counters().await?;
    assert_eq!(last, base);
    post(&pool, UNFIRM, json!({"ids":orders}), 200).await?;
    assert_eq!(counters().await?, (last + 1, base));
    // A call without a change does not count.
    post(&pool, UNFIRM, json!({"ids":orders}), 200).await?;
    assert_eq!(counters().await?, (last + 1, base));
    plan(&pool).await?;
    assert_eq!(counters().await?, (last + 1, last + 1));
    Ok(())
}

// Test 24 of the design, for firm orders.
#[sqlx::test(migrations = "../../migrations")]
async fn a_simulation_no_longer_counts_the_firm_orders(pool: PgPool) -> Result<()> {
    let (_, orders) = firmed(&pool).await?;
    let blocked = async || -> Result<bool> {
        let settings = json!({"start_date":"2026-01-05","days":3,"policies":[{"name":"base"}]});
        let answer = post(&pool, "/api/simulation/check", settings, 200).await?;
        Ok(rows(&answer, "errors")?
            .iter()
            .any(|error| error["code"] == "firm_planned_orders"))
    };
    assert!(blocked().await?);
    post(&pool, UNFIRM, json!({"ids":orders}), 200).await?;
    assert!(!blocked().await?);
    Ok(())
}

// Tests 12 and 26 of the design, for firm orders.
#[sqlx::test(migrations = "../../migrations")]
async fn a_stored_schedule_and_its_summary_do_not_change(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    let resources = ["ASSY", "MACH"].map(|center| {
        json!({
            "site_location":"PLANT", "code":center, "name":center, "resource_type":"work_center",
            "work_center":{"site_location":"PLANT","number":center}, "shift_calendar":"DAY"
        })
    });
    post(&pool, "/api/import", json!({
        "shift_calendar":[{"code":"DAY","name":"Day shift"}],
        "shift_calendar_window":[{"shift_calendar":"DAY","weekday":0,"start_time":"08:00","end_time":"16:00"}],
        "sched_resource":resources,
        "sched_bom_operation_policy":[
            {"bom_operation":"BOM-PUMP-PLANT-A-10","fixed_run_s":600},
            {"bom_operation":"BOM-ROTOR-PLANT-A-10","fixed_run_s":600}
        ]
    }), 200).await?;
    let run = post(&pool, MRP, json!({"snapshot_at":SNAPSHOT}), 200).await?["run_id"].clone();
    let schedule = async || -> Result<String> {
        let result = post(&pool, SCHEDULE, json!({"snapshot_at":SNAPSHOT}), 200).await?;
        Ok(result["run_id"].as_str().context("Missing run")?.to_owned())
    };
    // One schedule has the planned orders, and the other one has the firm orders.
    let mut schedules = vec![schedule().await?];
    let input = json!({"run":run,"filters":{}});
    post(&pool, FIRM, input.clone(), 200).await?;
    schedules.push(schedule().await?);
    let stored = async || -> Result<Vec<Value>> {
        let mut docs = Vec::new();
        for id in &schedules {
            for path in ["/api/scheduling/summary", "/api/scheduling"] {
                docs.push(get(&pool, &format!("{path}?run={id}")).await?);
            }
        }
        docs.push(get(&pool, "/api/mrp/table/mrp_supply?sort=id").await?);
        Ok(docs)
    };
    let before = stored().await?;
    let firm_orders = rows(&before[3], "sched_order")?;
    assert!(!firm_orders.is_empty());
    assert!(
        firm_orders
            .iter()
            .all(|o| o["firm_planned_order_id"].is_string())
    );
    assert!(before[0]["sales_lines"]["evaluated"].as_i64() > Some(0));
    let orders = ids(&pool, "mrp_firm_planned_order").await?;
    post(&pool, UNFIRM, json!({"ids":orders}), 200).await?;
    assert_eq!(stored().await?, before);
    post(&pool, FIRM, input, 200).await?;
    assert_eq!(stored().await?, before);
    Ok(())
}

// Test 25 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn unfirming_finishes_after_the_client_disconnects(pool: PgPool) -> Result<()> {
    use tokio::{
        io::AsyncWriteExt,
        net::{TcpListener, TcpStream},
        time::{Duration, sleep, timeout},
    };
    let (_, orders) = firmed(&pool).await?;
    let mut lock = pool.begin().await?;
    sqlx::query("SELECT FROM mrp_planning_control FOR UPDATE")
        .execute(&mut *lock)
        .await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let router = wamn_planning_api::router(pool.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let mut client = TcpStream::connect(address).await?;
    let body = json!({"ids":orders}).to_string();
    let request = format!(
        "POST {UNFIRM} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    client.write_all(request.as_bytes()).await?;
    timeout(Duration::from_secs(5), async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM pg_stat_activity
             WHERE datname = current_database() AND cardinality(pg_blocking_pids(pid)) > 0)",
        )
        .fetch_one(&pool)
        .await?
        {
            sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, sqlx::Error>(())
    })
    .await??;
    drop(client);
    sleep(Duration::from_millis(100)).await;
    lock.rollback().await?;
    timeout(Duration::from_secs(5), async {
        while with_status(&pool, "cancelled").await? != orders.len() {
            sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    server.abort();
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_database_error_changes_no_order_of_the_part(pool: PgPool) -> Result<()> {
    let (_, orders) = firmed(&pool).await?;
    let service = PgPool::connect_lazy_with(pool.connect_options().as_ref().clone());
    let reply = fail_next_connection(&service, UNFIRM, json!({"ids":orders})).await?;
    assert_eq!(reply.status, 500, "{}", reply.body);
    // PostgreSQL stops one of two transactions that wait for each other.
    for (code, status) in [("40P01", 409), ("23514", 500)] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE OR REPLACE FUNCTION stop_change() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'test' USING ERRCODE = '{code}'; END $$;
             CREATE OR REPLACE TRIGGER stop_change BEFORE UPDATE ON mrp_planning_control
             FOR EACH ROW EXECUTE FUNCTION stop_change()"
        )))
        .execute(&pool)
        .await?;
        let error = post(&pool, UNFIRM, json!({"ids":orders}), status).await?;
        if status == 409 {
            assert_eq!(
                error,
                json!({"code":"conflict","message":
                    "Another transaction conflicted with this one. Send the request again."})
            );
        }
        assert_eq!(with_status(&pool, "firmed").await?, orders.len());
    }
    Ok(())
}

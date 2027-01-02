use super::{call, convert, demo, firm, get, plan, post, rows};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const FIRM: &str = "/api/mrp/planned-order/firm";
const CONVERT: &str = "/api/mrp/firm-planned-order/convert";

pub(super) async fn ids(pool: &PgPool, table: &str) -> Result<Vec<String>> {
    let doc = get(pool, &format!("/api/mrp/table/{table}?sort=id")).await?;
    rows(&doc, "rows")?
        .iter()
        .map(|row| Ok(row["id"].as_str().context("Missing id")?.to_owned()))
        .collect()
}

#[sqlx::test(migrations = "../../migrations")]
async fn parts_visit_each_id_once_even_as_firmed_orders_leave_the_filter(
    pool: PgPool,
) -> Result<()> {
    demo(&pool).await?;
    let run = plan(&pool).await?;
    for (path, table, filters) in [
        (FIRM, "mrp_planned_order", json!({})),
        (
            CONVERT,
            "mrp_firm_planned_order",
            json!({"status":"firmed"}),
        ),
    ] {
        let expected = ids(&pool, table).await?;
        assert!(expected.len() > 2);
        let mut input = json!({"run":run["run_id"],"filters":filters,"limit":2});
        let mut count = 0;
        loop {
            let part = post(&pool, path, input.clone(), 200).await?;
            let size = 2.min(expected.len() - count);
            assert_eq!(part["selected"], size);
            assert_eq!(part["done"], size);
            assert_eq!(part["already_done"], 0);
            assert_eq!(part["failed"], 0);
            assert_eq!(part["failures"], json!([]));
            if path == CONVERT {
                let converted = rows(&part, "orders")?;
                assert_eq!(converted.len(), size);
                for (order, id) in converted.iter().zip(&expected[count..]) {
                    assert_eq!(order["id"], *id);
                    let retry = post(&pool, &convert(id), json!({}), 200).await?;
                    assert_eq!(retry["created"], false);
                    assert_eq!(order["order_id"], retry["order_id"]);
                    assert_eq!(order["order_type"], retry["order_type"]);
                }
            }
            count += size;
            assert_eq!(part["remaining"], expected.len() - count);
            if count == expected.len() {
                assert_eq!(part.get("next_after"), Some(&Value::Null));
                break;
            }
            assert_eq!(part["next_after"], expected[count - 1]);
            input["after"] = part["next_after"].clone();
        }
        input["after"] = json!(expected.last());
        let end = post(&pool, path, input, 200).await?;
        assert_eq!(end["selected"], 0);
        assert_eq!(end["remaining"], 0);
        assert_eq!(end.get("next_after"), Some(&Value::Null));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn duplicate_ids_and_a_missing_middle_order_preserve_both_commits(
    pool: PgPool,
) -> Result<()> {
    demo(&pool).await?;
    plan(&pool).await?;
    for (path, table) in [
        (FIRM, "mrp_planned_order"),
        (CONVERT, "mrp_firm_planned_order"),
    ] {
        let all = ids(&pool, table).await?;
        let first = &all[0];
        let last = all.last().context("Missing orders")?;
        let missing = Uuid::from_u128(Uuid::parse_str(first)?.as_u128() + 1).to_string();
        assert!(first < &missing && &missing < last && !all.contains(&missing));
        let single = if path == FIRM { firm } else { convert };
        let error = post(&pool, &single(&missing), json!({}), 404).await?;
        let input = json!({"ids":[last,missing,first,last]});
        let part = post(&pool, path, input.clone(), 200).await?;
        assert_eq!(part["selected"], 3);
        assert_eq!(part["done"], 2);
        assert_eq!(part["failed"], 1);
        assert_eq!(part["already_done"], 0);
        assert_eq!(
            part["failures"],
            json!([{"id":missing,"code":error["code"],"message":error["message"]}])
        );
        assert_eq!(part.get("next_after"), Some(&Value::Null));
        assert!(part.get("remaining").is_none());
        for id in [first, last] {
            assert_eq!(
                post(&pool, &single(id), json!({}), 200).await?["created"],
                false
            );
        }
        let retry = post(&pool, path, input, 200).await?;
        assert_eq!(retry["already_done"], 2);
        assert_eq!(retry["done"], 0);
        assert_eq!(retry["failed"], 1);
        if path == CONVERT {
            assert_eq!(part["orders"][0]["id"], *first);
            assert_eq!(part["orders"][1]["id"], *last);
            assert_eq!(
                retry["orders"][1]["order_id"],
                part["orders"][1]["order_id"]
            );
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn invalid_selections_write_nothing_and_the_limit_counts_distinct_ids(
    pool: PgPool,
) -> Result<()> {
    demo(&pool).await?;
    let run = plan(&pool).await?["run_id"].clone();
    post(&pool, FIRM, json!({"filters":{}}), 400).await?;
    for (path, table) in [
        (FIRM, "mrp_planned_order"),
        (CONVERT, "mrp_firm_planned_order"),
    ] {
        let id = &ids(&pool, table).await?[0];
        let mut many = vec![id.clone()];
        many.extend((0..1000).map(|i| Uuid::from_u128(u128::MAX - i).to_string()));
        post(&pool, path, json!({"ids":many}), 422).await?;
        for body in [
            json!({}),
            json!({"ids":[]}),
            json!({"ids":[id,"oops"]}),
            json!({"ids":[id],"filters":{},"run":run}),
            json!({"ids":[id],"extra":true}),
            json!({"run":run,"filters":{},"extra":true}),
            json!({"run":run,"filters":{"offset":1}}),
            json!({"run":run,"filters":{"search_in":"item.number"}}),
            json!({"run":run,"filters":{},"after":"oops"}),
            json!({"run":null,"filters":{}}),
            json!({"run":run,"filters":{},"after":null}),
            json!({"run":run,"filters":[]}),
            json!({"run":run,"filters":{},"limit":0}),
            json!({"run":run,"filters":{},"limit":1001}),
        ] {
            post(&pool, path, body, 400).await?;
        }
        let duplicate = format!(r#"{{"run":{run},"filters":{{"id":"{id}","id":"{id}"}}}}"#);
        call(&pool, "POST", path, duplicate.as_bytes(), 400).await?;
        let part = post(&pool, path, json!({"ids":vec![id;1001]}), 200).await?;
        assert_eq!(part["selected"], 1);
        assert_eq!(part["done"], 1);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn joined_search_selects_from_the_requested_run_after_supersession(
    pool: PgPool,
) -> Result<()> {
    demo(&pool).await?;
    let run = plan(&pool).await?["run_id"].clone();
    let filter =
        json!({"search":"uMp","search_in":"item.number","order_type":["work"],"quantity_from":1});
    let part = post(&pool, FIRM, json!({"run":run,"filters":filter}), 200).await?;
    assert_eq!(part["selected"], 1);
    assert_eq!(part["done"], 1);
    let next = plan(&pool).await?["run_id"].clone();
    let stale = post(&pool, FIRM, json!({"run":run,"filters":{}}), 200).await?;
    assert_eq!(stale["already_done"], 1);
    assert_eq!(stale["done"], 0);
    let failures = rows(&stale, "failures")?;
    assert!(!failures.is_empty());
    assert_eq!(stale["failed"], failures.len());
    for entry in failures {
        let single = post(
            &pool,
            &firm(entry["id"].as_str().context("Missing id")?),
            json!({}),
            409,
        )
        .await?;
        assert_eq!(entry["code"], single["code"]);
        assert_eq!(entry["message"], single["message"]);
    }
    assert_eq!(
        post(&pool, CONVERT, json!({"run":next,"filters":{}}), 200).await?["selected"],
        0
    );
    assert_eq!(
        post(
            &pool,
            CONVERT,
            json!({"run":run,"filters":{"search":"shaft","search_in":"item.number"}}),
            200
        )
        .await?["selected"],
        0
    );
    assert_eq!(
        post(&pool, CONVERT, json!({"run":run,"filters":filter}), 200).await?["done"],
        1
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn conversion_reports_dates_and_fallbacks_only_on_creation(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    let run = plan(&pool).await?["run_id"].clone();
    post(&pool, FIRM, json!({"run":run,"filters":{}}), 200).await?;
    sqlx::query(
        "UPDATE item_planning_policy SET gr_processing_days=1
         WHERE item_id=(SELECT id FROM item WHERE number='SHAFT')",
    )
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE mrp_firm_planned_order_line SET consuming_operation_id = NULL
         WHERE bom_operation_line_id = (SELECT id FROM bom_operation_line WHERE number='BOM-ROTOR-PLANT-A-10-1')")
        .execute(&pool)
        .await?;
    let input = json!({"filters":{}});
    let part = post(&pool, CONVERT, input.clone(), 200).await?;
    assert_eq!(part["failed"], 0);
    let warnings = rows(&part, "warnings")?;
    assert_eq!(warnings.len(), 2);
    for warning in warnings {
        let order = rows(&part, "orders")?
            .iter()
            .find(|o| o["id"] == warning["id"])
            .context("No matching order")?;
        assert_eq!(warning["order_id"], order["order_id"]);
        assert_eq!(warning["created"], true);
        if warning["order_type"] == "purchase" {
            let change = &warning["availability_change"];
            let frozen: chrono::NaiveDate = serde_json::from_value(change["frozen_date"].clone())?;
            assert_eq!(change["operational_date"], json!(frozen.succ_opt()));
            assert_eq!(warning["fallback_assignments"], json!([]));
        } else {
            assert_eq!(warning["order_type"], "work");
            let line: String = sqlx::query_scalar("SELECT id::text FROM mrp_firm_planned_order_line WHERE firm_planned_order_id=$1::text::uuid")
                .bind(warning["id"].as_str()).fetch_one(&pool).await?;
            assert_eq!(
                warning["fallback_assignments"],
                json!([{"firm_planned_order_line_id":line,"line_number":1,"operation_number":10}])
            );
            assert_eq!(warning.get("availability_change"), Some(&Value::Null));
        }
    }
    let retry = post(&pool, CONVERT, input, 200).await?;
    assert_eq!(retry["already_done"], part["selected"]);
    assert_eq!(retry["warnings"], json!([]));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_lost_pool_stops_the_part_with_a_service_error(pool: PgPool) -> Result<()> {
    pool.close().await;
    for path in [FIRM, CONVERT] {
        let reply = post(&pool, path, json!({"ids":[Uuid::nil().to_string()]}), 500).await?;
        assert_eq!(reply["code"], "internal_error");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn conversion_finishes_the_part_after_the_client_disconnects(pool: PgPool) -> Result<()> {
    use tokio::{
        io::AsyncWriteExt,
        net::{TcpListener, TcpStream},
        time::{Duration, sleep, timeout},
    };
    demo(&pool).await?;
    let run = plan(&pool).await?;
    post(&pool, FIRM, json!({"run":run["run_id"],"filters":{}}), 200).await?;
    let orders = ids(&pool, "mrp_firm_planned_order").await?;
    assert!(orders.len() > 2);

    // Let the first conversion commit and hold the second until the client leaves.
    let mut lock = pool.begin().await?;
    sqlx::query("SELECT id FROM mrp_firm_planned_order WHERE id=$1 FOR UPDATE")
        .bind(Uuid::parse_str(&orders[1])?)
        .fetch_one(&mut *lock)
        .await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let router = wamn_planning_api::router(pool.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let mut client = TcpStream::connect(address).await?;
    let body = json!({"ids":orders}).to_string();
    let request = format!(
        "POST {CONVERT} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    client.write_all(request.as_bytes()).await?;
    async fn wait_for(pool: &PgPool, count: usize) -> Result<()> {
        let expected = i64::try_from(count)?;
        timeout(Duration::from_secs(5), async {
            while sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM mrp_firm_planned_order WHERE status='converted'",
            )
            .fetch_one(pool)
            .await?
                != expected
            {
                sleep(Duration::from_millis(10)).await;
            }
            Ok::<_, sqlx::Error>(())
        })
        .await??;
        Ok(())
    }
    wait_for(&pool, 1).await?;
    drop(client);
    lock.rollback().await?;
    wait_for(&pool, orders.len()).await?;
    server.abort();
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn conversion_finds_retained_orders_without_the_origin_run(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    plan(&pool).await?;
    let planned = ids(&pool, "mrp_planned_order").await?;
    post(&pool, FIRM, json!({"ids":&planned[..2]}), 200).await?;
    // Model a retained claim whose origin is no longer in the run ledger.
    let (id, origin): (String, String) = sqlx::query_as(
        "UPDATE mrp_firm_planned_order
         SET origin_run_id=uuidv7(), origin_planned_order_id=uuidv7()
         WHERE origin_planned_order_id=$1 RETURNING id::text, origin_run_id::text",
    )
    .bind(Uuid::parse_str(&planned[0])?)
    .fetch_one(&pool)
    .await?;
    let selection = json!({"run":origin,"filters":{}});
    post(&pool, FIRM, selection.clone(), 404).await?;
    let result = post(&pool, CONVERT, selection, 200).await?;
    assert_eq!(result["selected"], 1);
    assert_eq!(result["done"], 1);
    assert_eq!(result["orders"][0]["id"], id);
    let empty = post(
        &pool,
        CONVERT,
        json!({"run":Uuid::nil().to_string(),"filters":{}}),
        200,
    )
    .await?;
    assert_eq!(empty["selected"], 0);
    Ok(())
}

// Fail exactly one new connection, independent of the real server's auth settings.
// The local listener requests SCRAM. SQLx rejects the control character in the
// test username during SASL preparation and returns Error::Configuration.
pub(super) async fn fail_next_connection(
    service: &PgPool,
    path: &str,
    input: Value,
) -> Result<super::common::Response> {
    use sqlx::postgres::{PgConnectOptions, PgSslMode};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        time::{Duration, timeout},
    };

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let original = service.connect_options();
    service.set_connect_options(
        PgConnectOptions::new_without_pgpass()
            .host("127.0.0.1")
            .port(listener.local_addr()?.port())
            .ssl_mode(PgSslMode::Disable)
            .username("invalid\u{7}")
            .password("")
            .database("test"),
    );
    let reject = async {
        let (mut socket, _) = listener.accept().await?;
        // A subsequent acquire would reach the real test database again.
        service.set_connect_options(original.as_ref().clone());
        let size = socket.read_u32().await?;
        anyhow::ensure!((4..=8192).contains(&size));
        socket
            .read_exact(&mut vec![0; usize::try_from(size - 4)?])
            .await?;
        // PostgreSQL AuthenticationSASL with one mechanism.
        socket
            .write_all(b"R\0\0\0\x17\0\0\0\x0aSCRAM-SHA-256\0\0")
            .await?;
        Ok::<_, anyhow::Error>(())
    };
    let body = serde_json::to_vec(&input)?;
    let request = super::common::request(service, "POST", path, "application/json", &body);
    let (reply, ()) = timeout(Duration::from_secs(5), async {
        tokio::try_join!(request, reject)
    })
    .await??;
    Ok(reply)
}

#[sqlx::test(migrations = "../../migrations")]
async fn authentication_configuration_errors_return_a_service_error(pool: PgPool) -> Result<()> {
    let service = PgPool::connect_lazy_with(pool.connect_options().as_ref().clone());
    let reply =
        fail_next_connection(&service, CONVERT, json!({"ids":[Uuid::nil().to_string()]})).await?;
    assert_eq!(reply.status, 500, "{}", reply.body);
    assert_eq!(
        serde_json::from_str::<Value>(&reply.body)?,
        json!({
            "code":"internal_error","message":"The request failed inside the service."
        })
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_failed_reconnect_preserves_the_first_commit_and_stops_before_the_last_order(
    pool: PgPool,
) -> Result<()> {
    demo(&pool).await?;
    plan(&pool).await?;
    let planned = ids(&pool, "mrp_planned_order").await?;
    // Start with one live connection. Retire it after the first order commits.
    let service = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .after_release(|_, _| Box::pin(async { Ok(false) }))
        .connect_with(pool.connect_options().as_ref().clone())
        .await?;
    let reply = fail_next_connection(&service, FIRM, json!({"ids":&planned[..3]})).await?;
    let committed: Vec<String> = sqlx::query_scalar(
        "SELECT origin_planned_order_id::text FROM mrp_firm_planned_order
         ORDER BY origin_planned_order_id",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(committed, planned[..1], "{}", reply.body);
    assert_eq!(reply.status, 500, "{}", reply.body);
    assert_eq!(
        serde_json::from_str::<Value>(&reply.body)?,
        json!({
            "code":"internal_error","message":"The request failed inside the service."
        })
    );
    Ok(())
}

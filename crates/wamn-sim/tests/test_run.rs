//! Tests of changes for single items, with the start of a completed run.

#[path = "common/factory.rs"]
mod factory;

use factory::{Factory, TestResult, decimal, settings};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sim_core::settings::{EventVariants, Range};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::{
    Error, ItemCheckRequest, TestRequest, check_test, delete_runs, read_item_check, read_record,
    read_test, start_run, start_test,
};

fn request(value: Value) -> TestResult<TestRequest> {
    Ok(serde_json::from_value(value)?)
}

/// Runs two policies in two conditions with random run times.
async fn first(pool: &PgPool) -> TestResult<Uuid> {
    let mut settings = settings(20, &["base", "weekly"]);
    settings.trials = 3;
    settings.seed = 5;
    settings.max_extra_days = 0;
    settings.policies[1].replan_days = 7;
    settings.event_variants = EventVariants {
        run_time_pct: vec![
            Range::normal(decimal("0"), decimal("30")),
            Range::normal(decimal("20"), decimal("90")),
        ],
        ..EventVariants::default()
    };
    let run = start_run(pool, settings.into()).await?;
    let id = run.run_id();
    run.complete(|_| {}).await?;
    Ok(id)
}

fn changes() -> Value {
    json!([
        {"item": "test-shell", "site": "test-site", "safety_stock_qty": {"set": "40"}},
        {"item": "test-pump", "site": "test-site", "order_period_days": {"set": 9}}
    ])
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_test_has_the_first_run_and_each_change(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let first = first(&pool).await?;
    let all = request(json!({"policy": 2, "items": changes(), "note": "top items"}))?;
    let check = check_test(&pool, first, &all).await?;
    assert!(check.can_start, "{:?}", check.errors);
    assert!(check.estimate.is_some());
    let names: Vec<_> = check
        .policies
        .iter()
        .map(|row| row["name"].clone())
        .collect();
    let expected = [
        "weekly",
        "Safety stock test-shell at test-site",
        "Order period test-pump at test-site",
        "All changes",
    ];
    assert_eq!(names, expected);

    let run = start_test(&pool, first, &all).await?;
    let id = run.run_id();
    let error = read_test(&pool, id).await.err();
    assert!(error.is_some_and(|error| error.is_not_completed()));
    run.complete(|_| {}).await?;
    let record = read_record(&pool, id).await?;
    assert_eq!(record.settings["test"]["first_run_id"], first.to_string());
    assert_eq!(record.settings["seed"], 5);
    assert_eq!(record.start_settings().get("test"), None);
    // A test can start from each policy of a test. The time comes from its first run.
    let again = |policy| request(json!({"policy": policy, "items": changes()}));
    for (policy, expected) in [
        (
            4,
            "All changes, Safety stock test-shell at test-site, Order period test-pump at test-site, All changes (2)",
        ),
        (
            2,
            "Safety stock test-shell at test-site, Safety stock test-shell at test-site (2), Order period test-pump at test-site, All changes",
        ),
    ] {
        let check = check_test(&pool, id, &again(policy)?).await?;
        assert!(check.can_start, "{:?}", check.errors);
        let names = check.policies.iter().filter_map(|row| row["name"].as_str());
        assert_eq!(names.collect::<Vec<_>>().join(", "), expected);
    }
    let check = check_test(&pool, first, &all).await?;
    let from = check.estimate.map(|estimate| estimate.from_run);
    assert_eq!(from, Some(first.to_string()));
    let result = read_test(&pool, id).await?;
    assert_eq!(
        (result.first_run_exists, result.base_matches_first_run),
        (true, Some(true))
    );
    assert_eq!(result.policies.len(), 3);
    let shell = &result.policies[0];
    assert_eq!(shell.change.as_ref(), changes().get(0));
    assert_eq!(shell.conditions.len(), 2);
    let case = &shell.conditions[0];
    let stock = case.stock_value.mean.ok_or("mean")?;
    assert!(stock > Decimal::ZERO, "{case:?}");
    let holding = stock * decimal("20") * Decimal::from(20) / Decimal::from(36_500);
    let mean = case.holding_cost.mean.ok_or("mean")?;
    assert!(
        (mean - holding).abs() < decimal("0.00001"),
        "{mean} and {holding}"
    );
    assert!(case.late_days.mean.is_some() && case.lines_on_time.p90.is_some());
    assert_eq!(result.policies[2].change, None);

    // A work center with more hours is a change like that of an item.
    let press = json!({"work_center": "test-press", "site": "test-site", "extra_hours": "2"});
    let both = json!({"policy": 1, "condition": 1, "items": [changes()[0], press]});
    let run = start_test(&pool, first, &request(both)?).await?;
    let more = run.run_id();
    run.complete(|_| {}).await?;
    let result = read_test(&pool, more).await?;
    assert_eq!(
        result.policies[1].policy,
        "Extra hours test-press at test-site: 2"
    );
    assert_eq!(result.policies[1].change.as_ref(), Some(&press));
    let record = read_record(&pool, more).await?;
    let policies = &record.settings["policies"];
    let hours = json!([{"work_center": "test-press", "site": "test-site", "hours": "2"}]);
    assert_eq!(policies[1].get("extra_hours"), None);
    assert_eq!(policies[2]["extra_hours"], hours);
    assert_eq!(policies[3]["extra_hours"], hours);
    assert_eq!(result.base_matches_first_run, Some(true));

    // Another catalog gives other results of the policy without a change.
    sqlx::query("UPDATE item SET unit_cost = 9 WHERE number = 'test-shell'")
        .execute(&pool)
        .await?;
    let one = json!({"policy": 1, "condition": 2, "items": [changes()[1]]});
    let run = start_test(&pool, first, &request(one)?).await?;
    let other = run.run_id();
    run.complete(|_| {}).await?;
    let result = read_test(&pool, other).await?;
    assert_eq!(result.base_matches_first_run, Some(false));
    assert_eq!(
        (result.policies.len(), result.policies[0].conditions.len()),
        (1, 1)
    );

    // The test stays after a delete of the first run.
    delete_runs(&pool, &[first]).await?;
    let result = read_test(&pool, id).await?;
    assert_eq!(
        (result.first_run_exists, result.base_matches_first_run),
        (false, None)
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_wrong_test_names_its_fault(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let first = first(&pool).await?;
    let faults = async |body: Value| -> TestResult<Vec<String>> {
        let error: Option<Error> = check_test(&pool, first, &request(body)?).await.err();
        let error = error.ok_or("no error")?;
        Ok(error
            .setting_faults()
            .iter()
            .map(ToString::to_string)
            .collect())
    };
    let entry =
        json!({"item": "test-shell", "site": "test-site", "order_early_days": {"set": 400}});
    for (body, fault) in [
        (
            json!({"policy": 3, "items": changes()}),
            "policy is not a policy of the first run",
        ),
        (
            json!({"policy": 1, "condition": 3, "items": changes()}),
            "condition is not a condition of the first run",
        ),
        (
            json!({"policy": 1, "items": [entry]}),
            "items[0].order_early_days.set must be from 0 to 366",
        ),
        (
            json!({"policy": 1, "items": [{"item": "a", "site": "b", "order_early_days": {"purchased": {"set": 1}}}]}),
            "items[0].order_early_days.purchased is not a known setting",
        ),
        (
            json!({"policy": 1, "items": [
                {"item": "a", "site": "b", "order_early_days": {"set": 1}},
                {"work_center": "a", "site": "b", "extra_hours": "25"}
            ]}),
            "items[1].extra_hours must be from 0 to 24",
        ),
        (
            json!({"policy": 1, "items": [
                {"item": "a", "site": "b", "order_early_days": {"set": 1}},
                {"work_center": "a", "site": "b", "extra_hours": "3", "hours": "2"}
            ]}),
            "items[1].hours is not a known setting",
        ),
        (
            json!({"policy": 1, "items": [
                {"item": "a", "site": "b", "order_early_days": {"set": 1}},
                {"work_center": "a", "site": "b", "extra_hours": "2"},
                {"work_center": "a", "site": "b", "extra_hours": "3"}
            ]}),
            "items[2] is equal to the work center and the site of entry 2",
        ),
    ] {
        assert_eq!(faults(body).await?.first().map(String::as_str), Some(fault));
    }
    let body = request(json!({"policy": 1, "items": changes()}))?;
    let unknown = check_test(&pool, Uuid::nil(), &body).await.err();
    assert!(unknown.is_some_and(|error| error.is_unknown_run()));
    let plain = read_test(&pool, first).await.err();
    assert!(plain.is_some_and(|error| error.is_invalid_settings()));
    // An unknown item is a fault of its case, and the first policy has no such change.
    let nut = json!([{"item": "nut", "site": "test-site", "order_early_days": {"set": 1}}]);
    let answer = check_test(&pool, first, &request(json!({"policy": 1, "items": nut}))?).await?;
    let cases = answer.cases.ok_or("cases")?;
    let text = cases[2].error_message.as_deref().unwrap_or_default();
    assert!(
        text.contains("item nut at test-site has no planning policy"),
        "{text}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_test_keeps_the_rules_of_its_policy(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let first = first(&pool).await?;
    // The second policy is one of an old run, and the first one has no results in condition 2.
    sqlx::raw_sql(
        r#"ALTER TABLE sim_run DISABLE TRIGGER sim_run_update_guard;
           UPDATE sim_run SET settings = jsonb_set(settings, '{policies,1}',
               (settings #> '{policies,1}') - 'schedule_days' - 'release_days'
                   - 'allow_short_production'
               || '{"item_settings": {"items": [{"item": "test-shell", "site": "test-site",
                    "safety_stock_days": {"set": 5}}]}}');
           ALTER TABLE sim_case DISABLE TRIGGER USER;
           UPDATE sim_case SET status = 'failed', error_message = 'x'
           WHERE policy_number = 1 AND condition_number = 2"#,
    )
    .execute(&pool)
    .await?;
    let entry = json!({"item": "test-shell", "site": "test-site", "safety_stock_qty": null,
        "order_early_days": {"set": 7}});
    let body = request(json!({"policy": 2, "items": [entry]}))?;
    let check = check_test(&pool, first, &body).await?;
    assert!(check.can_start, "{:?}", check.errors);
    for policy in &check.policies {
        let settings = &policy["settings"];
        assert_eq!(settings["schedule_days"], 7);
        assert_eq!(settings["release_days"], 0);
        assert_eq!(settings["allow_short_production"], false);
    }
    // A null is no change, so the item keeps its safety stock.
    let changed = &check.policies[1];
    assert_eq!(changed["name"], "Order early test-shell at test-site");
    assert_eq!(
        changed["settings"]["item_settings"]["items"],
        json!([{"item": "test-shell", "site": "test-site", "safety_stock_days": {"set": 5},
            "order_early_days": {"set": 7}}])
    );

    let mut body = request(json!({"policy": 1, "items": changes()}))?;
    let error = check_test(&pool, first, &body).await.err();
    let error = error.ok_or("no error")?;
    assert_eq!(
        error.setting_faults()[0].to_string(),
        "condition must be one with results, because the policy failed in condition 2"
    );
    body.condition = Some(1);
    assert!(check_test(&pool, first, &body).await?.can_start);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_proposal_of_the_list_starts_a_test(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    // Nobody can use so many shells, and the safety stock asks for 30 of them.
    f.west.stock("many", f.shell, 500).await?;
    sqlx::query("UPDATE item_planning_policy SET safety_stock_qty = 30 WHERE item_id = $1")
        .bind(f.shell)
        .execute(&pool)
        .await?;
    let first = first(&pool).await?;
    let request = ItemCheckRequest {
        policy: 1,
        condition: 1,
        search: Some("SHELL".into()),
        by_item: Some(true),
        limit: 10,
        ..ItemCheckRequest::default()
    };
    let list = read_item_check(&pool, first, &request).await?;
    assert_eq!(list["total"], 1, "{list}");
    let proposals = list["rows"][0]["proposals"].as_array().ok_or("proposals")?;
    let much = proposals
        .iter()
        .find(|row| row["problem"] == "too_much_stock");
    let much = much.ok_or("no proposal")?;
    assert_eq!(
        (
            &much["setting"],
            &much["mode"],
            &much["value"],
            &much["reason"]
        ),
        (
            &json!("safety_stock_qty"),
            &json!("set"),
            &json!("0"),
            &Value::Null
        )
    );
    // 26 pumps in 20 days, 90 percent of the started ones are good, and 2 percent of allowance.
    let demand: Decimal = sqlx::query_scalar(
        "SELECT daily_demand FROM sim_item_check
         WHERE sim_run_id = $1 AND item_id = $2 AND policy_number = 1 AND condition_number = 1",
    )
    .bind(first)
    .bind(f.shell)
    .fetch_one(&pool)
    .await?;
    assert_eq!(demand.round_dp(6), decimal("1.473333"));
    // The list shows the change in the form that the test accepts.
    let test = self::request(json!({"policy": 1, "condition": 1, "items": [much["change"]]}))?;
    let run = start_test(&pool, first, &test).await?;
    let id = run.run_id();
    run.complete(|_| {}).await?;
    let result = read_test(&pool, id).await?;
    assert_eq!(result.holding_cost_pct, Some(decimal("20")));
    assert_eq!(result.policies[0].change.as_ref(), Some(&much["change"]));

    // The present value has the changes of the policy of the run.
    let request = ItemCheckRequest {
        policy: 2,
        condition: 1,
        limit: 10,
        search: request.search,
        ..ItemCheckRequest::default()
    };
    let list = read_item_check(&pool, id, &request).await?;
    let proposals = list["rows"][0]["proposals"].as_array().ok_or("proposals")?;
    let much = proposals
        .iter()
        .find(|row| row["problem"] == "too_much_stock");
    let reason = much.map(|row| row["reason"].clone()).ok_or("no reason")?;
    assert_eq!(
        reason,
        "This item has no safety stock. Fewer units in stock need smaller orders."
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn item_tests_count_policies_before_copying_them(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?.demand().await?;
    let id = first(&pool).await?;
    let items = [
        ("wire", "east"),
        ("motor", "east"),
        ("motor", "site"),
        ("shell", "site"),
        ("bolt", "site"),
        ("pump", "site"),
        ("slow", "site"),
        ("valve", "site"),
        ("cap", "site"),
    ];
    let mut entries: Vec<_> = items
        .into_iter()
        .map(|(item, site)| {
            json!({"item":format!("test-{item}"), "site":format!("test-{site}"),
            "safety_stock_qty":{"set":"40"}})
        })
        .collect();
    for center in ["test-press", "test-site-center"] {
        entries.push(json!({"work_center":center, "site":"test-site", "extra_hours":"2"}));
    }
    let body = request(json!({"policy":1,"items":entries}))?;
    let check = check_test(&pool, id, &body).await?;
    assert!(check.can_start, "{:?}", check.errors);
    assert_eq!(check.policies.len(), 13);
    let changes =
        |count: usize| request(json!({"policy":1, "items":vec![entries[0].clone();count]}));
    for (count, message) in [
        (0, "must have at least 1 entry"),
        (
            499,
            "gives 501 policies * 1 condition * 2 event combinations = 1002 cases. The limit is 1000.",
        ),
        (
            1100,
            "gives 1102 policies * 1 condition * 2 event combinations = 2204 cases. The limit is 1000.",
        ),
    ] {
        let error = check_test(&pool, id, &changes(count)?)
            .await
            .err()
            .ok_or("accepted")?;
        assert_eq!(error.setting_faults()[0].message, message);
    }
    Ok(())
}

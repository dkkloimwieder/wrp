//! Admission counts individual items before expanding policies.

use serde_json::{Value, json};
use sqlx::PgPool;
use wamn_sim::{complete_settings, parse_settings};

fn settings(values: u32) -> Value {
    let items: Vec<_> = (1..=10_000)
        .map(|i| json!({"item":i.to_string(),"site":"S","safety_stock_qty":{"set":"1"}}))
        .collect();
    json!({
        "start_date":"2026-01-05","warm_up_days":0,"days":1,"trials":1,
        "policies":[{"name":"base","item_settings":{"items":items}}],
        "vary":[{"place":"policy","setting":"max_days_early","values":(1..=values).collect::<Vec<_>>()}]
    })
}

#[sqlx::test(migrations = "../../migrations")]
async fn vary_counts_written_and_new_item_entries(pool: PgPool) {
    let run = complete_settings(&pool, parse_settings(&settings(19)).unwrap())
        .await
        .unwrap();
    assert_eq!(run.run.policies.len(), 20);
    assert!(
        run.run
            .policies
            .iter()
            .all(|p| p.item_settings.items.len() == 10_000)
    );
    for (values, count) in [(20, "210000"), (999, "10000000")] {
        let error = complete_settings(&pool, parse_settings(&settings(values)).unwrap())
            .await
            .unwrap_err();
        let message = &error.setting_faults()[0].message;
        assert!(
            message.contains(count) && message.contains("200000"),
            "{message}"
        );
        assert!(message.contains("a group or for all items"));
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn group_changes_do_not_count_as_item_entries(pool: PgPool) {
    let mut input = settings(19);
    input["policies"][0]["item_settings"]["safety_stock_qty"] =
        json!({"purchased":{"percent":"20"}});
    let run = complete_settings(&pool, parse_settings(&input).unwrap())
        .await
        .unwrap();
    assert_eq!(run.run.policies.len(), 20);
}
